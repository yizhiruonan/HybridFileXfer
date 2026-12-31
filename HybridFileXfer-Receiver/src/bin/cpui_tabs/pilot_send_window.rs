//! CPUI-owned native picker window projection for the isolated send entry.
//!
//! This module owns the host-side handoff state (`PilotSend`) and the CPUI
//! `PickerView` for one owned child window. It does not open a window itself:
//! `pilot_send_host` synchronises the real cpui window from `App::update`, and
//! `PilotApp::ui` routes the picker window's frame here.
//!
//! Only `PickerSnapshot::Choose` from the existing draft is ever rendered.
//! This picker view never supplies `PickerOutcome::VerifiedSuccess` or a fake
//! failure/cancel result. Real authoritative send terminal/uncertain notices
//! come from the independent `pilot_send_receipts::send_notice` projection and
//! are surfaced by `PilotApp` in the main window message; they are never
//! fabricated from queue or progress observations here.
//! Leaving the Choose screen — dismissed, expired, enqueued or refused after
//! the one-shot confirmation — closes the picker and surfaces only the neutral
//! queue text from `PilotSend::status_text()`: queued means "已加入待发送列表
//! （尚未发送）". That queue wording is not a delivery result.

use std::path::{Path, PathBuf};

use cpui::{Options, Ui, Window};

use super::lifecycle::LifecycleSnapshot;
use super::picker::{self, PickerIntent, PickerSnapshot, PickerTheme, PickerView};
use super::pilot_send::{
    HandoffOutcome, HandoffPhase, PendingSink, PilotSend, SendControlFacts, StageError,
};
use super::pilot_send_draft::DraftOutcome;

const SEND_WINDOW_KEY: &str = "isolated-cpui-pilot-send-picker";
#[cfg(feature = "formal-release")]
const SEND_WINDOW_TITLE: &str = "发送到手机";
#[cfg(not(feature = "formal-release"))]
const SEND_WINDOW_TITLE: &str = "发送到手机 · CPUI 试用";

/// The one private CPUI window identity used for the send picker. It is a
/// named window of this process, not an OS class or registered message.
pub(super) fn picker_window() -> Window {
    Window::named(SEND_WINDOW_KEY)
}

/// Native CPUI child options: owned by CPUI's main window (no taskbar button
/// of its own, hides/closes with its parent), fixed preferred width, and the
/// preferred content height from the existing picker projection.
pub(super) fn picker_window_options(snapshot: &PickerSnapshot) -> Options {
    Options::new(SEND_WINDOW_TITLE)
        .parent(Window::MAIN)
        .size(
            picker::PICKER_WINDOW_WIDTH,
            picker::content_height(snapshot),
        )
        .resizable(false)
}

/// Result of one picker frame or one direct dismissal.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SendPickerEvent {
    /// Neutral status to publish to the CPUI main window, if any.
    pub(super) status: Option<String>,
    /// True when the draft/picker is no longer active; the host closes the
    /// native window after this frame.
    pub(super) close: bool,
}

/// Host-side send handoff plus picker rendering state. One instance per app.
#[derive(Debug)]
pub(super) struct SendPicker {
    send: PilotSend,
    view: PickerView,
    snapshot: Option<PickerSnapshot>,
    notice: Option<String>,
}

impl SendPicker {
    pub(super) fn new() -> Self {
        Self {
            send: PilotSend::new(),
            view: PickerView::new(),
            snapshot: None,
            notice: None,
        }
    }

    /// Stage one already-admitted explicit delivery. This only creates the
    /// inert draft/Choose snapshot; it never chooses a phone or enqueues.
    pub(super) fn stage(
        &mut self,
        paths: Vec<PathBuf>,
        lifecycle: &LifecycleSnapshot,
    ) -> Result<u64, StageError> {
        self.stage_with_target(paths, None, lifecycle)
    }

    /// Stage one delivery, optionally pinned to an exact direct-send key.
    pub(super) fn stage_with_target(
        &mut self,
        paths: Vec<PathBuf>,
        target: Option<&str>,
        lifecycle: &LifecycleSnapshot,
    ) -> Result<u64, StageError> {
        let round = self.send.stage(paths, target, lifecycle)?;
        self.notice = None;
        self.sync_draft(lifecycle);
        Ok(round)
    }

    /// Direct device SendTo: stage bound to one exact session key and confirm
    /// immediately through the same guarded `PilotSend::handle_intent` used by
    /// the picker's explicit SendOne gesture. No picker window or pending
    /// snapshot is kept. On any refusal the unconfirmed draft is discarded and
    /// the exact refusal text is returned; nothing is enqueued on failure.
    pub(super) fn stage_and_confirm(
        &mut self,
        paths: Vec<PathBuf>,
        target: &str,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        sink: &mut dyn PendingSink,
        admit: &mut dyn FnMut(&Path) -> Result<(), String>,
    ) -> Result<String, String> {
        let round = self
            .stage_with_target(paths, Some(target), lifecycle)
            .map_err(|error| format!("未开始发送：{}", error.message()))?;
        let key = picker::SessionKey::new(target);
        let outcome = self.send.handle_intent(
            PickerIntent::SendOne { round, key },
            lifecycle,
            control,
            admit,
            sink,
        );
        self.snapshot = None;
        match outcome {
            HandoffOutcome::Enqueued(_) => Ok(self.send.status_text().to_owned()),
            _ => {
                let message = self.send.status_text().to_owned();
                let _ = self.send.discard_unconfirmed_draft();
                self.snapshot = None;
                self.notice = None;
                Err(message)
            }
        }
    }

    /// Refresh only the display projection from the current lifecycle. No
    /// confirm intent is ever synthesized here.
    pub(super) fn sync_draft(&mut self, lifecycle: &LifecycleSnapshot) {
        let Some(snapshot) = self.send.refresh_draft(lifecycle) else {
            self.snapshot = None;
            return;
        };
        match self.send.phase() {
            HandoffPhase::Choosing { .. } => self.snapshot = Some(snapshot),
            HandoffPhase::Expired { .. } => {
                self.snapshot = None;
                self.notice = Some(self.send.status_text().to_owned());
            }
            _ => self.snapshot = None,
        }
    }

    /// Read-only queue ownership refresh for the one batch this host already
    /// enqueued through `PilotSend`. Before a real confirmation there is no
    /// batch, so this cannot touch the global queue.
    pub(super) fn refresh_batch(&mut self, sink: &mut dyn PendingSink) {
        let _ = self.send.refresh_batch(sink);
    }

    pub(super) fn has_batch(&self) -> bool {
        self.send.batch().is_some()
    }

    pub(super) fn snapshot(&self) -> Option<&PickerSnapshot> {
        self.snapshot.as_ref()
    }

    pub(super) fn status_text(&self) -> &str {
        self.send.status_text()
    }

    pub(super) fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    /// Draw the current Choose snapshot with the existing picker view and
    /// route at most one returned intent through the existing PilotSend guard.
    ///
    /// Toggle/Retry only affect the open draft. Only a real rendered
    /// SendOne/SendSelected gesture can reach the guarded confirmation inside
    /// PilotSend, and only its Confirmed outcome calls the injected sink.
    #[cfg_attr(not(test), allow(clippy::too_many_arguments))]
    pub(super) fn show(
        &mut self,
        ui: &mut Ui<'_>,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        dark: bool,
        sink: &mut dyn PendingSink,
        admit: &mut dyn FnMut(&Path) -> Result<(), String>,
    ) -> SendPickerEvent {
        self.sync_draft(lifecycle);
        if self.snapshot.is_none() {
            return SendPickerEvent {
                status: self.take_notice(),
                close: true,
            };
        }

        let theme = PickerTheme::for_dark(dark);
        let intent = {
            let snapshot = self
                .snapshot
                .as_ref()
                .expect("snapshot presence checked immediately above");
            let preferred_height = picker::content_height(snapshot);
            if (ui.window_size().1 - preferred_height).abs() > 0.5 {
                ui.set_window_size(picker::PICKER_WINDOW_WIDTH, preferred_height);
            }
            self.view.show(ui, snapshot, &theme)
        };
        let Some(intent) = intent else {
            return SendPickerEvent {
                status: self.take_notice(),
                close: false,
            };
        };
        self.route(intent, lifecycle, control, sink, admit)
    }

    fn route(
        &mut self,
        intent: PickerIntent,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        sink: &mut dyn PendingSink,
        admit: &mut dyn FnMut(&Path) -> Result<(), String>,
    ) -> SendPickerEvent {
        let outcome = self
            .send
            .handle_intent(intent, lifecycle, control, admit, sink);
        let still_choosing = matches!(self.send.phase(), HandoffPhase::Choosing { .. });
        if still_choosing {
            self.sync_draft(lifecycle);
        } else {
            self.snapshot = None;
        }

        // Selection bookkeeping and pure Refresh acknowledgements stay inside
        // the open picker; they are not send outcomes and must not replace
        // the main window's feedback line.
        let quiet = matches!(
            &outcome,
            HandoffOutcome::Draft(DraftOutcome::ChoiceChanged { .. })
                | HandoffOutcome::Draft(DraftOutcome::Retry { .. })
        );
        let mut status = if quiet {
            None
        } else {
            let text = self.send.status_text();
            (!text.is_empty()).then(|| text.to_owned())
        };
        if self.snapshot.is_none() {
            // Expiry may have been recorded by refresh_draft above.
            if let Some(notice) = self.take_notice() {
                status = Some(notice);
            } else if status.is_none() {
                let text = self.send.status_text();
                if !text.is_empty() {
                    status = Some(text.to_owned());
                }
            }
        }
        SendPickerEvent {
            status,
            close: self.snapshot.is_none(),
        }
    }

    /// Dismiss only the open draft (title-bar close or window open failure).
    /// Routed through PilotSend as the existing non-confirming Cancel intent,
    /// which never calls the queue sink mutation and never deletes a file.
    pub(super) fn dismiss(
        &mut self,
        lifecycle: &LifecycleSnapshot,
        sink: &mut dyn PendingSink,
    ) -> Option<String> {
        if let HandoffPhase::Choosing { round } = self.send.phase() {
            let mut admit = |_: &Path| -> Result<(), String> { Ok(()) };
            let _ = self.send.handle_intent(
                PickerIntent::Cancel { round },
                lifecycle,
                SendControlFacts::default(),
                &mut admit,
                sink,
            );
        }
        self.snapshot = None;
        let notice = self.take_notice();
        let text = self.send.status_text().to_owned();
        notice.or_else(|| (!text.is_empty()).then_some(text))
    }

    /// Host hide/quit teardown: truly discard an unconfirmed draft, not just
    /// its rendered projection. Clearing only `snapshot` would leave
    /// `PilotSend` in `Choosing`, so the next non-closing `sync_draft` would
    /// resurrect the old picker. `discard_unconfirmed_draft` clears only the
    /// inert draft; it never confirms, enqueues, withdraws, cancels a
    /// transfer or deletes a file. An already enqueued owned batch stays
    /// tracked for read-only queue projection.
    pub(super) fn abort(&mut self) {
        let _ = self.send.discard_unconfirmed_draft();
        self.snapshot = None;
        self.notice = None;
        self.view = PickerView::new();
    }

    #[cfg(test)]
    pub(super) fn probes(&self) -> &picker::PickerProbes {
        &self.view.probes
    }
}
