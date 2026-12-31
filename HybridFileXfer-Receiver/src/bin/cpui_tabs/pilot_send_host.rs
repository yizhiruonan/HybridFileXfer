//! CPUI host controller for the isolated private send entry.
//!
//! `PilotApp` feeds this controller from its own main-window frame (OLE file
//! drop, the visible "发送文件…" footer command, the window-local shortcut and
//! that command's native file dialog result), and from CPUI's own Explorer
//! SendTo shortcut / launch-argument / same-user handoff through
//! [`SendHost::offer_sendto`] (which carries no window frame). It then
//! synchronises one owned CPUI child window from `App::update`. Every
//! accepted delivery only becomes an inert Choose draft: nothing here
//! auto-selects a device, enqueues or sends. The controller never registers
//! OS integration of its own, never reads real config/pairing/identity/trust/
//! log data, and only reaches the real process `pending` queue through the
//! existing `PilotSend::handle_intent` with a real one-shot ConfirmedDraft.

use std::path::{Path, PathBuf};

use cpui::{AppControl, FileDialog, FileDialogOutcome, Options, Ui, Window};

use super::lifecycle::LifecycleSnapshot;
use super::pilot_send::{PendingSink, SendControlFacts};
use super::pilot_send_entry::{
    admit_file_picker, admit_main_window_drop, admit_sendto_shortcut, is_send_shortcut,
    send_shortcut, ExplicitDelivery, SEND_DIALOG_TITLE,
};
use super::pilot_send_window::{picker_window, picker_window_options, SendPicker};

/// CPUI-owned file-dialog correlation key. Distinct from the receive-folder
/// dialog key used by `PilotApp::main_ui`.
pub(super) const SEND_DIALOG_KEY: &str = "isolated-cpui-pilot-send-files";

/// Feedback from one main-window observation. `changed` asks the host to
/// repaint/wake; `status` is the neutral line for the existing main message
/// area (never a delivery/success claim).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SendFeedback {
    pub(super) status: Option<String>,
    pub(super) changed: bool,
}

/// Minimal window side effects used by [`SendHost::tick`]. Production uses
/// the real cpui `AppControl`; deterministic host tests use a recorder so an
/// abort followed by non-closing ticks can prove that no open request occurs.
pub(super) trait PickerWindowOps {
    fn contains_picker(&self, window: Window) -> bool;
    fn open_picker_window(&mut self, window: Window, options: Options);
    fn close_picker_window(&mut self, window: Window);
    fn focus_picker_window(&mut self, window: Window);
}

impl PickerWindowOps for AppControl<'_> {
    fn contains_picker(&self, window: Window) -> bool {
        self.windows().contains(&window)
    }

    fn open_picker_window(&mut self, window: Window, options: Options) {
        self.open_window(window, options);
    }

    fn close_picker_window(&mut self, window: Window) {
        self.close_window(window);
    }

    fn focus_picker_window(&mut self, window: Window) {
        self.focus_window(window);
    }
}

/// Host controller: one picker/draft, one owned native child window.
#[derive(Debug)]
pub(super) struct SendHost {
    picker: SendPicker,
    /// A window open has been requested from `App::update` and has not yet
    /// been observed in `AppControl::windows()`.
    open_requested: bool,
    focus_requested: bool,
}

impl SendHost {
    pub(super) fn new() -> Self {
        Self {
            picker: SendPicker::new(),
            open_requested: false,
            focus_requested: false,
        }
    }

    /// Admit and stage one explicit delivery. Succeeds only as an inert
    /// draft/Choose window; it never enqueues and never auto-selects a phone.
    pub(super) fn offer(
        &mut self,
        delivery: ExplicitDelivery,
        lifecycle: &LifecycleSnapshot,
    ) -> Result<u64, String> {
        match self.picker.stage(delivery.into_paths(), lifecycle) {
            Ok(round) => {
                self.focus_requested = true;
                Ok(round)
            }
            Err(error) => Err(format!("未开始发送：{}", error.message())),
        }
    }

    /// Admit and stage one delivery handed over by CPUI's own Explorer SendTo
    /// static shortcut, CPUI's own `--cpui-receiver-pilot --send <files...>`
    /// launch arguments, or a same-user handoff already received by the
    /// running CPUI instance. These deliveries have no CPUI window frame, so
    /// only the shared payload bounds and the existing `PilotSend::stage`
    /// lexical/duplicate/draft checks apply. On success this only creates the
    /// inert Choose draft and requests focus for the picker; it never selects
    /// a device, enqueues or sends. On any refusal the existing draft/batch is
    /// left unchanged.
    pub(super) fn offer_sendto(
        &mut self,
        paths: Vec<PathBuf>,
        lifecycle: &LifecycleSnapshot,
    ) -> Result<u64, String> {
        let delivery = admit_sendto_shortcut(paths)
            .map_err(|refusal| format!("未开始发送：{}", refusal.message()))?;
        self.offer(delivery, lifecycle)
    }

    /// Direct-device SendTo (`--send-to <route_key> <paths...>`): admit the
    /// paths, pin the draft to that exact session key and confirm it through
    /// the same guarded PilotSend handoff. This never opens the picker; on
    /// success it returns the neutral queued status and on refusal nothing is
    /// enqueued and the draft is discarded.
    pub(super) fn offer_sendto_target(
        &mut self,
        paths: Vec<PathBuf>,
        target: &str,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        sink: &mut dyn PendingSink,
    ) -> Result<String, String> {
        let delivery = admit_sendto_shortcut(paths)
            .map_err(|refusal| format!("未开始发送：{}", refusal.message()))?;
        let mut admit = |path: &Path| super::pilot_send::check_source_path(path);
        self.picker.stage_and_confirm(
            delivery.into_paths(),
            target,
            lifecycle,
            control,
            sink,
            &mut admit,
        )
    }

    pub(super) fn status_text(&self) -> &str {
        self.picker.status_text()
    }

    /// Open the CPUI-owned multi-file picker, or bring the already-open send
    /// picker forward. The dialog is native and local; CPUI ignores a second
    /// request while one of its dialogs is already open.
    pub(super) fn request_file_dialog(&mut self, ui: &mut Ui<'_>) -> bool {
        if self.picker.snapshot().is_some() {
            self.focus_requested = true;
            ui.waker().wake();
            return false;
        }
        ui.show_file_dialog(
            SEND_DIALOG_KEY,
            FileDialog::open_files().title(SEND_DIALOG_TITLE),
        );
        true
    }

    /// Observe only CPUI's own main-window frame. Must be called from
    /// `PilotApp::main_ui` for `Window::MAIN` while not closing.
    pub(super) fn observe_main(
        &mut self,
        ui: &mut Ui<'_>,
        lifecycle: &LifecycleSnapshot,
    ) -> SendFeedback {
        let mut feedback = SendFeedback::default();
        if ui.window() != Window::MAIN {
            return feedback;
        }

        // 1. User physically dropped files onto the CPUI main window. cpui's own
        // OLE target reports them here; nothing is read from WM_COPYDATA or any
        // command line.
        let dropped = ui.dropped_files().to_vec();
        let mut accepted_drop = false;
        if !dropped.is_empty() {
            match admit_main_window_drop(ui.window(), &dropped) {
                Ok(delivery) => match self.offer(delivery, lifecycle) {
                    Ok(_) => {
                        accepted_drop = true;
                        feedback.status = Some(self.status_text().to_owned());
                        feedback.changed = true;
                    }
                    Err(message) => {
                        feedback.status = Some(message);
                        feedback.changed = true;
                    }
                },
                Err(refusal) => {
                    feedback.status = Some(refusal.message());
                    feedback.changed = true;
                }
            }
        }

        // 2. Result of the CPUI-owned file dialog requested by the visible
        // "发送文件…" command or the window-local shortcut. Convert to owned
        // data before touching Ui again.
        enum PickedDialog {
            None,
            Chosen(Vec<PathBuf>),
            Unavailable,
        }
        let picked = match ui.file_dialog_outcome(SEND_DIALOG_KEY) {
            Some(FileDialogOutcome::Chosen(paths)) => PickedDialog::Chosen(paths.to_vec()),
            Some(FileDialogOutcome::Unavailable) => PickedDialog::Unavailable,
            _ => PickedDialog::None,
        };
        match picked {
            PickedDialog::Chosen(paths) => {
                if accepted_drop || self.picker.snapshot().is_some() {
                    feedback.status =
                        Some("已有进行中的发送选择，本次所选文件未加入（尚未发送）".to_owned());
                    feedback.changed = true;
                } else {
                    match admit_file_picker(ui.window(), paths) {
                        Ok(delivery) => match self.offer(delivery, lifecycle) {
                            Ok(_) => {
                                feedback.status = Some(self.status_text().to_owned());
                                feedback.changed = true;
                            }
                            Err(message) => {
                                feedback.status = Some(message);
                                feedback.changed = true;
                            }
                        },
                        Err(refusal) => {
                            feedback.status = Some(refusal.message());
                            feedback.changed = true;
                        }
                    }
                }
            }
            PickedDialog::Unavailable => {
                feedback.status = Some("无法打开文件选择框（未开始发送）".to_owned());
                feedback.changed = true;
            }
            PickedDialog::None => {}
        }

        // 3. CPUI main-window shortcut only. There is no global hotkey.
        let shortcut = send_shortcut();
        if is_send_shortcut(ui.window(), shortcut) && ui.shortcut_pressed(shortcut) {
            if self.request_file_dialog(ui) || self.focus_requested {
                feedback.changed = true;
            }
            ui.waker().wake();
        }

        feedback
    }

    /// Render the CPUI send picker's own frame and route its explicit intent.
    /// The host calls this only when `ui.window() == picker_window()`.
    #[cfg_attr(not(test), allow(clippy::too_many_arguments))]
    pub(super) fn show_picker(
        &mut self,
        ui: &mut Ui<'_>,
        lifecycle: &LifecycleSnapshot,
        control: SendControlFacts,
        dark: bool,
        sink: &mut dyn PendingSink,
        admit: &mut dyn FnMut(&Path) -> Result<(), String>,
    ) -> Option<String> {
        let event = self.picker.show(ui, lifecycle, control, dark, sink, admit);
        if event.close {
            ui.close_window();
            self.open_requested = false;
            self.focus_requested = false;
        }
        event.status
    }

    /// Drive the owned child window from `App::update`: refresh the read-only
    /// device projection, open/focus/close the native CPUI window and track
    /// only the queue state of an already-enqueued owned batch. Returns a
    /// neutral status when the queue state or lifecycle visibly changed.
    pub(super) fn tick<A: PickerWindowOps>(
        &mut self,
        app: &mut A,
        lifecycle: &LifecycleSnapshot,
        closing: bool,
        sink: &mut dyn PendingSink,
    ) -> Option<String> {
        let mut status = None;
        if self.picker.has_batch() {
            let before = self.picker.status_text().to_owned();
            self.picker.refresh_batch(sink);
            let after = self.picker.status_text();
            if before != after {
                status = Some(after.to_owned());
            }
        }

        if closing {
            self.abort();
        } else {
            self.picker.sync_draft(lifecycle);
            if let Some(notice) = self.picker.take_notice() {
                status = Some(notice);
            }
        }

        let window = picker_window();
        let present = app.contains_picker(window);
        if self.picker.snapshot().is_some() {
            if present {
                self.open_requested = false;
                if std::mem::take(&mut self.focus_requested) {
                    app.focus_picker_window(window);
                }
            } else if self.open_requested {
                // The CPUI window could not be created: cancel only our open
                // draft (never a pending batch) and report neutral failure.
                self.open_requested = false;
                self.focus_requested = false;
                let _ = self.picker.dismiss(lifecycle, sink);
                status = Some("发送选择窗不可用，已取消本次发送选择（未入队）".to_owned());
            } else {
                let options = self.picker.snapshot().map(picker_window_options);
                if let Some(options) = options {
                    self.open_requested = true;
                    self.focus_requested = true;
                    app.open_picker_window(window, options);
                }
            }
        } else if present {
            app.close_picker_window(window);
            self.open_requested = false;
            self.focus_requested = false;
        } else {
            self.open_requested = false;
            self.focus_requested = false;
        }
        status
    }

    /// Title-bar close of the owned picker: dismiss the draft only. Never
    /// cancels an active transfer, never withdraws or clears pending entries.
    pub(super) fn dismiss_titlebar(
        &mut self,
        lifecycle: &LifecycleSnapshot,
        sink: &mut dyn PendingSink,
    ) -> Option<String> {
        self.open_requested = false;
        self.focus_requested = false;
        self.picker.dismiss(lifecycle, sink)
    }

    /// Tray-hide / app-quit teardown: truly discard the internal unconfirmed
    /// draft and its window flags. It never confirms, enqueues, withdraws or
    /// deletes; an owned batch already enqueued stays tracked for read-only
    /// queue projection.
    pub(super) fn abort(&mut self) {
        self.open_requested = false;
        self.focus_requested = false;
        self.picker.abort();
    }

    #[cfg(test)]
    pub(super) fn probes(&self) -> &super::picker::PickerProbes {
        self.picker.probes()
    }

    #[cfg(test)]
    fn snapshot(&self) -> Option<&super::picker::PickerSnapshot> {
        self.picker.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::super::lifecycle::LifecyclePhase;
    use super::super::picker::{content_height, PickerStage, PICKER_WINDOW_WIDTH};
    use super::super::pilot_send::{
        NOTICE_CHOOSING, NOTICE_NO_DRAFT, NOTICE_QUEUED, NOTICE_TAKEN, NOTICE_WITHDRAWN,
    };
    use super::super::pilot_send_entry::{DeliveryOrigin, MAX_ENTRY_PATHS};
    use super::*;
    use hfx_receiver::engine::EngineState;
    use hfx_receiver::pending::{
        OwnedBatch, OwnedBatchState, OwnedEnqueueError, OwnedTicket, OwnedWithdrawal,
    };
    use std::collections::{BTreeMap, HashMap};

    const KEY_A: &str = "R5CT12345ABCDEFG";
    const KEY_B: &str = "R5CT98765ZYXWVUT";

    fn p(name: &str) -> PathBuf {
        PathBuf::from(format!("C:/hfx-send-fixture/{name}"))
    }

    fn connected(channels: &[&str]) -> EngineState {
        EngineState::Connected(
            channels
                .iter()
                .map(|channel| (*channel).to_owned())
                .collect(),
        )
    }

    fn running(generation: u64, entries: Vec<(&str, EngineState)>) -> LifecycleSnapshot {
        let mut sessions = BTreeMap::new();
        for (key, state) in entries {
            sessions.insert(key.to_owned(), state);
        }
        LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(generation),
            sessions,
        }
    }

    fn one_connected(generation: u64) -> LifecycleSnapshot {
        running(generation, vec![(KEY_A, connected(&["wlan0"]))])
    }

    fn two_connected(generation: u64) -> LifecycleSnapshot {
        running(
            generation,
            vec![
                (KEY_A, connected(&["wlan0"])),
                (KEY_B, connected(&["wlan0", "eth0"])),
            ],
        )
    }

    #[derive(Debug, Default)]
    struct FakeSink {
        calls: Vec<(Vec<PathBuf>, String)>,
        next_ticket: u64,
        states: HashMap<OwnedTicket, OwnedBatchState>,
        owned_reads: usize,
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
            let ticket = OwnedTicket(self.next_ticket);
            self.next_ticket += 1;
            self.states.insert(ticket, OwnedBatchState::Queued);
            Ok(OwnedBatch {
                ticket,
                target: target.to_owned(),
                paths,
            })
        }

        fn owned_state(&mut self, ticket: OwnedTicket) -> Option<OwnedBatchState> {
            self.owned_reads += 1;
            self.states.get(&ticket).copied()
        }

        fn withdraw_owned(&mut self, ticket: OwnedTicket) -> OwnedWithdrawal {
            self.withdraw_calls += 1;
            OwnedWithdrawal::AlreadyWithdrawn { ticket }
        }
    }

    /// Deterministic substitute for cpui's real `AppControl` window surface.
    /// It records every open/close/focus request from `SendHost::tick` without
    /// creating any native window.
    #[derive(Debug, Default)]
    struct RecordingApp {
        windows: Vec<Window>,
        opened: Vec<(Window, Options)>,
        closed: Vec<Window>,
        focused: Vec<Window>,
    }

    impl PickerWindowOps for RecordingApp {
        fn contains_picker(&self, window: Window) -> bool {
            self.windows.contains(&window)
        }

        fn open_picker_window(&mut self, window: Window, options: Options) {
            self.opened.push((window, options));
            self.windows.push(window);
        }

        fn close_picker_window(&mut self, window: Window) {
            self.closed.push(window);
            self.windows.retain(|open| *open != window);
        }

        fn focus_picker_window(&mut self, window: Window) {
            self.focused.push(window);
        }
    }

    struct PickerHarness {
        host: SendHost,
        lifecycle: LifecycleSnapshot,
        control: SendControlFacts,
        sink: FakeSink,
        last_status: Option<String>,
    }

    impl cpui::App for PickerHarness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let mut admit = |_: &Path| -> Result<(), String> { Ok(()) };
            let status = self.host.show_picker(
                ui,
                &self.lifecycle,
                self.control,
                false,
                &mut self.sink,
                &mut admit,
            );
            if status.is_some() {
                self.last_status = status;
            }
        }
    }

    fn harness_for(lifecycle: LifecycleSnapshot, paths: &[PathBuf]) -> PickerHarness {
        let mut host = SendHost::new();
        let delivery = admit_main_window_drop(Window::MAIN, paths).expect("fixture drop admitted");
        assert_eq!(host.offer(delivery, &lifecycle), Ok(1));
        PickerHarness {
            host,
            lifecycle,
            control: SendControlFacts::default(),
            sink: FakeSink::new(),
            last_status: None,
        }
    }

    fn offscreen(height: f32) -> (cpui::Context, cpui::Offscreen) {
        let target = cpui::Offscreen::new(PICKER_WINDOW_WIDTH, height, 1.0)
            .expect("CPUI offscreen renderer needs a usable system font");
        (cpui::Context::new(cpui::Theme::light()), target)
    }

    fn draw(ctx: &mut cpui::Context, target: &mut cpui::Offscreen, app: &mut PickerHarness) {
        ctx.frame(target, app);
    }

    fn center(rect: cpui::Rect) -> (f32, f32) {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    fn visible_text(ctx: &cpui::Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                node.label()
                    .map(str::to_owned)
                    .or_else(|| node.value().map(str::to_owned))
            })
            .collect()
    }

    /// Press only must not act. Release and settle are real cpui frames routed
    /// through SendHost -> PilotSend -> FakeSink. Returns the last neutral
    /// status published during the gesture.
    fn click_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut PickerHarness,
        at: (f32, f32),
    ) -> Option<String> {
        app.last_status = None;
        let before = app.sink.calls.len();
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        draw(ctx, target, app);
        assert_eq!(
            app.sink.calls.len(),
            before,
            "press alone must never enqueue"
        );
        ctx.input.released = true;
        ctx.input.down = false;
        draw(ctx, target, app);
        ctx.input.released = false;
        ctx.input.pointer = None;
        draw(ctx, target, app);
        app.last_status.take()
    }

    fn direct_send_rect(app: &PickerHarness, key: &str) -> cpui::Rect {
        app.host
            .probes()
            .direct
            .iter()
            .find(|(session, _)| session.as_str() == key)
            .expect("connected row must expose its direct Send control")
            .1
    }

    #[test]
    fn offer_only_stages_and_bad_relative_paths_fail_before_any_draft() {
        let lifecycle = one_connected(3);
        let paths = vec![p("one.bin"), p("二.txt")];
        let delivery = admit_main_window_drop(Window::MAIN, &paths).unwrap();
        assert_eq!(delivery.origin(), DeliveryOrigin::MainWindowDrop);
        let mut host = SendHost::new();
        let sink = FakeSink::new();
        assert_eq!(host.offer(delivery, &lifecycle), Ok(1));
        assert!(sink.calls.is_empty(), "staging never enqueues");
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        let snapshot = host.snapshot().expect("Choose snapshot exists");
        assert_eq!(snapshot.round, 1);
        assert_eq!(snapshot.summary, "2 个文件");
        assert!(!host.picker.has_batch());

        // Existing lexical admission still runs after the private gate; a
        // relative path creates no draft and reaches no queue.
        let mut second = SendHost::new();
        let relative = vec![PathBuf::from("relative-not-absolute.bin")];
        let delivery = admit_main_window_drop(Window::MAIN, &relative).expect(
            "entry layer only binds origin and bounds; lexical shape is PilotSendDraft's job",
        );
        let error = second.offer(delivery, &lifecycle).unwrap_err();
        assert!(error.contains("未开始发送"));
        assert!(error.contains("只接受绝对路径"));
        assert!(second.snapshot().is_none());
        assert!(!second.picker.has_batch());
        assert!(sink.calls.is_empty());
    }

    #[test]
    fn offer_sendto_stages_only_a_choose_draft_and_requests_focus_without_enqueue() {
        let lifecycle = one_connected(41);
        let paths = vec![p("sendto one.bin"), p("二.txt")];
        let mut host = SendHost::new();
        let mut sink = FakeSink::new();
        assert!(!host.focus_requested);
        assert_eq!(host.offer_sendto(paths.clone(), &lifecycle), Ok(1));
        assert!(
            sink.calls.is_empty(),
            "SendTo staging never enqueues, even with one connected phone"
        );
        assert_eq!(sink.owned_reads, 0);
        assert_eq!(sink.withdraw_calls, 0);
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        assert!(host.focus_requested, "SendTo draft requests focus");
        let snapshot = host.snapshot().expect("Choose snapshot exists");
        assert_eq!(snapshot.round, 1);
        assert_eq!(snapshot.summary, "2 个文件");
        assert!(matches!(snapshot.stage, PickerStage::Choose { .. }));
        assert!(
            !host.picker.has_batch(),
            "no batch exists before confirmation"
        );

        // The real tick path only opens and focuses the owned Choose window.
        let mut app = RecordingApp::default();
        assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
        assert_eq!(
            app.opened.len(),
            1,
            "SendTo opens the owned Choose picker once"
        );
        assert_eq!(app.opened[0].0, picker_window());
        assert_eq!(app.opened[0].1.parent, Some(Window::MAIN));
        // The open request is applied after update returns; the following
        // tick observes the owned window present and consumes the focus flag.
        assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
        assert_eq!(
            app.focused,
            vec![picker_window()],
            "focus requested for the SendTo draft"
        );
        assert!(sink.calls.is_empty(), "tick/open/focus never enqueue");
        assert_eq!(sink.owned_reads, 0);
        assert_eq!(sink.withdraw_calls, 0);
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        assert_eq!(host.snapshot().expect("still Choose").round, 1);

        // Existing lexical admission still runs: relative paths are refused
        // before any draft exists and leave no focus request behind.
        let mut second = SendHost::new();
        let second_sink = FakeSink::new();
        let error = second
            .offer_sendto(vec![PathBuf::from("relative-not-absolute.bin")], &lifecycle)
            .unwrap_err();
        assert!(error.starts_with("未开始发送："), "copy: {error}");
        assert!(error.contains("只接受绝对路径"), "copy: {error}");
        assert!(second.snapshot().is_none());
        assert!(!second.picker.has_batch());
        assert!(!second.focus_requested);
        assert!(
            second.status_text().is_empty(),
            "a refused first offer never claims an open draft or success"
        );
        assert!(second_sink.calls.is_empty());
        assert_eq!(second_sink.owned_reads, 0);
    }

    #[test]
    fn second_sendto_is_refused_while_a_draft_is_open_and_the_first_draft_survives() {
        let lifecycle = one_connected(42);
        let first = vec![p("first-sendto.bin")];
        let second = vec![p("second-a.bin"), p("second-b.bin"), p("second-c.bin")];
        let mut host = SendHost::new();
        let sink = FakeSink::new();
        assert_eq!(host.offer_sendto(first, &lifecycle), Ok(1));
        let before = host.snapshot().expect("first Choose draft").clone();
        assert_eq!(before.summary, "1 个文件");
        // Prove a refused offer does not re-request focus for the old draft.
        host.focus_requested = false;

        let error = host.offer_sendto(second, &lifecycle).unwrap_err();
        assert!(error.starts_with("未开始发送："), "copy: {error}");
        assert!(error.contains("上一轮发送选择仍在进行"), "copy: {error}");
        assert!(!error.contains("已发送") && !error.contains("成功"));
        assert_eq!(host.snapshot(), Some(&before), "old draft is unchanged");
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        assert!(!host.picker.has_batch());
        assert!(!host.focus_requested);
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);
        assert_eq!(sink.withdraw_calls, 0);

        // Entry-gate refusals (empty / too many paths) also leave the old
        // draft, its round and its summary untouched.
        let empty_error = host.offer_sendto(Vec::new(), &lifecycle).unwrap_err();
        assert!(empty_error.starts_with("未开始发送："));
        assert!(
            empty_error.contains("没有可发送的文件"),
            "copy: {empty_error}"
        );
        assert_eq!(host.snapshot(), Some(&before));
        let too_many: Vec<PathBuf> = (0..=MAX_ENTRY_PATHS)
            .map(|index| p(&format!("over-{index}.bin")))
            .collect();
        assert!(too_many.len() > MAX_ENTRY_PATHS);
        let many_error = host.offer_sendto(too_many, &lifecycle).unwrap_err();
        assert!(many_error.starts_with("未开始发送："));
        assert!(many_error.contains("文件过多"), "copy: {many_error}");
        assert_eq!(host.snapshot(), Some(&before));
        assert_eq!(host.status_text(), NOTICE_CHOOSING);
        assert!(!host.focus_requested);
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);
    }

    #[test]
    fn sendto_is_refused_while_an_owned_batch_is_active_and_batch_tracking_unchanged() {
        let lifecycle = one_connected(43);
        let mut app = harness_for(lifecycle.clone(), &[p("first-explicit.bin")]);
        let height = content_height(app.host.snapshot().unwrap());
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);
        let at = center(direct_send_rect(&app, KEY_A));
        let status = click_at(&mut ctx, &mut target, &mut app, at).expect("queued status");
        assert_eq!(status, NOTICE_QUEUED);
        assert_eq!(app.sink.calls.len(), 1);
        assert!(app.host.snapshot().is_none());
        assert!(app.host.picker.has_batch());
        let reads_before = app.sink.owned_reads;
        app.host.focus_requested = false;

        let error = app
            .host
            .offer_sendto(vec![p("late-sendto.bin")], &lifecycle)
            .unwrap_err();
        assert!(error.starts_with("未开始发送："), "copy: {error}");
        assert!(error.contains("已有待发送批次尚未结清"), "copy: {error}");
        assert!(!error.contains("已发送") && !error.contains("成功"));
        assert!(
            app.host.snapshot().is_none(),
            "refused SendTo creates no draft while a batch is active"
        );
        assert!(app.host.picker.has_batch(), "old batch stays tracked");
        assert_eq!(app.host.status_text(), NOTICE_QUEUED);
        assert!(!app.host.focus_requested);
        assert_eq!(app.sink.calls.len(), 1, "refused SendTo never enqueues");
        assert_eq!(app.sink.owned_reads, reads_before);
        assert_eq!(app.sink.withdraw_calls, 0);
    }

    #[test]
    fn picker_window_is_owned_by_cpui_main_and_uses_picker_geometry() {
        let lifecycle = one_connected(4);
        let paths = vec![p("owned.bin")];
        let host = harness_for(lifecycle, &paths).host;
        let snapshot = host.snapshot().expect("Choose snapshot");
        let options = picker_window_options(snapshot);
        assert_eq!(options.parent, Some(Window::MAIN));
        assert_eq!(options.size.0, PICKER_WINDOW_WIDTH);
        assert_eq!(options.size.1, content_height(snapshot));
        assert!(!options.resizable);
        assert_ne!(picker_window(), Window::MAIN);
        assert_eq!(picker_window(), picker_window());
    }

    #[test]
    fn offscreen_real_picker_renders_choose_and_only_release_enqueues_exactly_once() {
        let lifecycle = one_connected(7);
        let paths = vec![p("alpha.bin"), p("beta 二.txt")];
        let mut app = harness_for(lifecycle, &paths);
        let height = content_height(app.host.snapshot().unwrap());
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);

        let text = visible_text(&ctx).join("\n");
        assert!(
            text.contains("发送到手机"),
            "real picker title drawn: {text}"
        );
        assert!(
            text.contains("2 个文件"),
            "real draft summary drawn: {text}"
        );
        assert!(
            text.contains("R5CT1234"),
            "connected phone row drawn: {text}"
        );
        assert!(
            text.contains("已连接 · 1 条通道"),
            "real lifecycle status projected: {text}"
        );
        assert!(app.sink.calls.is_empty(), "drawing never enqueues");
        assert_eq!(app.host.status_text(), NOTICE_CHOOSING);
        assert!(app.host.snapshot().is_some());

        let at = center(direct_send_rect(&app, KEY_A));
        let status = click_at(&mut ctx, &mut target, &mut app, at);
        assert_eq!(
            app.sink.calls.len(),
            1,
            "one explicit send gesture => one enqueue"
        );
        assert_eq!(app.sink.calls[0].0, paths);
        assert_eq!(app.sink.calls[0].1, KEY_A);
        assert_eq!(status.as_deref(), Some(NOTICE_QUEUED));
        assert_eq!(app.host.status_text(), NOTICE_QUEUED);
        assert!(
            app.host.snapshot().is_none(),
            "picker closes after leaving Choose; it never fabricates a result screen"
        );
        assert!(status.unwrap().contains("尚未发送"));
        assert!(!app.host.status_text().contains("已发送"));
        assert!(!app.host.status_text().contains("成功"));

        // Further frames and stale coordinates cannot replay the consumed draft.
        app.last_status = None;
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.sink.calls.len(), 1);

        // Queue-ownership projection is read-only and stays neutral.
        app.sink.mark(OwnedTicket(1), OwnedBatchState::Offered);
        app.host.picker.refresh_batch(&mut app.sink);
        assert_eq!(app.host.status_text(), NOTICE_QUEUED);
        app.sink.mark(OwnedTicket(1), OwnedBatchState::Taken);
        app.host.picker.refresh_batch(&mut app.sink);
        assert_eq!(app.host.status_text(), NOTICE_TAKEN);
        assert!(app.host.status_text().contains("尚未确认"));
        assert!(!app.host.status_text().contains("已发送"));
        assert!(!app.host.status_text().contains("成功"));
        app.sink.mark(OwnedTicket(1), OwnedBatchState::Withdrawn);
        app.host.picker.refresh_batch(&mut app.sink);
        assert_eq!(app.host.status_text(), NOTICE_WITHDRAWN);
        assert!(!app.host.status_text().contains("已发送"));
        assert_eq!(app.sink.calls.len(), 1, "queue reads never enqueue again");
    }

    #[test]
    fn offscreen_busy_refusal_keeps_the_draft_open_then_later_explicit_click_enqueues_once() {
        let lifecycle = one_connected(8);
        let paths = vec![p("busy.bin")];
        let mut app = harness_for(lifecycle, &paths);
        app.control = SendControlFacts {
            receiving: true,
            sending: false,
        };
        let height = content_height(app.host.snapshot().unwrap());
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);
        let at = center(direct_send_rect(&app, KEY_A));
        let refused = click_at(&mut ctx, &mut target, &mut app, at).expect("neutral refusal line");
        assert!(
            app.sink.calls.is_empty(),
            "busy receive refuses before sink"
        );
        assert!(refused.contains("尚未入队"), "copy: {refused}");
        assert!(!refused.contains("已发送") && !refused.contains("成功"));
        assert!(
            app.host.snapshot().is_some(),
            "precheck refusal does not consume the draft"
        );

        // User retries after the transfer becomes idle: exactly one new click.
        app.control = SendControlFacts::default();
        draw(&mut ctx, &mut target, &mut app);
        let at = center(direct_send_rect(&app, KEY_A));
        let accepted = click_at(&mut ctx, &mut target, &mut app, at).expect("queued status");
        assert_eq!(accepted, NOTICE_QUEUED);
        assert_eq!(app.sink.calls.len(), 1);
        assert_eq!(app.sink.calls[0].1, KEY_A);
        assert!(app.host.snapshot().is_none());
    }

    #[test]
    fn offscreen_toggle_is_not_confirmation_and_cancel_dismisses_without_enqueue() {
        let lifecycle = one_connected(9);
        let paths = vec![p("cancel.bin")];
        let mut app = harness_for(lifecycle, &paths);
        let height = content_height(app.host.snapshot().unwrap());
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);

        let row = app
            .host
            .probes()
            .rows
            .iter()
            .find(|(session, _)| session.as_str() == KEY_A)
            .expect("row A")
            .1;
        let status = click_at(&mut ctx, &mut target, &mut app, center(row));
        assert!(
            status.is_none(),
            "selection bookkeeping is not a send status"
        );
        assert!(app.sink.calls.is_empty(), "checking a phone never enqueues");
        assert!(app.host.snapshot().is_some());
        draw(&mut ctx, &mut target, &mut app);
        assert!(visible_text(&ctx).join("\n").contains("发送到选中的 1 台"));

        // Footer Cancel dismisses only; it is not CancelSend and not queue IO.
        // Row markers are recorded each drawn frame.
        let cancel = app.host.probes().cancel.expect("cancel button drawn");
        let dismissed =
            click_at(&mut ctx, &mut target, &mut app, center(cancel)).expect("dismissal status");
        assert!(dismissed.contains("未入队"), "copy: {dismissed}");
        assert!(!dismissed.contains("已发送") && !dismissed.contains("成功"));
        assert!(app.sink.calls.is_empty());
        assert!(app.host.snapshot().is_none());
        assert!(!app.host.picker.has_batch());
    }

    #[test]
    fn offscreen_multi_target_send_is_refused_without_downgrade_or_partial_enqueue() {
        let lifecycle = two_connected(10);
        let paths = vec![p("multi.bin")];
        let mut app = harness_for(lifecycle, &paths);
        let height = content_height(app.host.snapshot().unwrap());
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);

        for key in [KEY_A, KEY_B] {
            draw(&mut ctx, &mut target, &mut app);
            let row = app
                .host
                .probes()
                .rows
                .iter()
                .find(|(session, _)| session.as_str() == key)
                .expect("connected row")
                .1;
            let status = click_at(&mut ctx, &mut target, &mut app, center(row));
            assert!(status.is_none());
        }
        draw(&mut ctx, &mut target, &mut app);
        let send_all = app.host.probes().send.expect("send-selected button");
        let refused = click_at(&mut ctx, &mut target, &mut app, center(send_all))
            .expect("multi-target refusal line");
        assert!(
            refused.contains("暂不支持同时发送到多台"),
            "copy: {refused}"
        );
        assert!(
            app.sink.calls.is_empty(),
            "never downgraded or partially enqueued"
        );
        assert!(!app.host.picker.has_batch());
        assert!(
            app.host.snapshot().is_some(),
            "draft remains open after multi-target refusal"
        );
        assert!(!refused.contains("已发送") && !refused.contains("成功"));
    }

    #[test]
    fn abort_then_nonclosing_tick_never_resurrects_the_discarded_draft() {
        let lifecycle = one_connected(21);
        let paths = vec![p("hidden-before-open.bin")];
        let mut host = SendHost::new();
        let mut sink = FakeSink::new();
        let delivery = admit_main_window_drop(Window::MAIN, &paths).expect("fixture drop admitted");
        assert_eq!(host.offer(delivery, &lifecycle), Ok(1));
        assert!(host.snapshot().is_some());
        assert_eq!(host.status_text(), NOTICE_CHOOSING);

        // Tray hide / quit cleanup can run while the app's closing flag stays
        // false (hide) or true (quit). It must cancel the internal Choosing
        // draft, not only hide the projection.
        host.abort();
        assert!(host.snapshot().is_none());
        assert_eq!(host.status_text(), NOTICE_NO_DRAFT);

        let mut app = RecordingApp::default();
        for _ in 0..4 {
            assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
            assert!(
                host.snapshot().is_none(),
                "aborted draft must never be re-projected or reopened"
            );
            assert_eq!(host.status_text(), NOTICE_NO_DRAFT);
        }
        assert!(
            app.opened.is_empty(),
            "discarded draft must not request an open"
        );
        assert!(app.focused.is_empty());
        assert!(app.closed.is_empty());
        assert!(app.windows.is_empty());
        assert!(sink.calls.is_empty(), "abort/tick never enqueue");
        assert_eq!(
            sink.owned_reads, 0,
            "pending ownership is never read without an owned batch"
        );
        assert_eq!(sink.withdraw_calls, 0);

        // The guard was truly dropped, not wedged: a later fresh explicit
        // delivery gets a new round and still only stages, never enqueues.
        let fresh = admit_main_window_drop(Window::MAIN, &[p("fresh-after-abort.bin")])
            .expect("fresh fixture admitted");
        assert_eq!(host.offer(fresh, &lifecycle), Ok(2));
        assert_eq!(host.snapshot().expect("fresh Choose snapshot").round, 2);
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);
    }

    #[test]
    fn abort_closes_an_already_open_picker_on_next_tick_without_reopen() {
        let lifecycle = one_connected(22);
        let paths = vec![p("hidden-after-open.bin")];
        let mut host = SendHost::new();
        let mut sink = FakeSink::new();
        let delivery = admit_main_window_drop(Window::MAIN, &paths).unwrap();
        assert_eq!(host.offer(delivery, &lifecycle), Ok(1));

        let mut app = RecordingApp::default();
        assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
        assert_eq!(app.opened.len(), 1, "normal offer opens once");
        assert_eq!(app.opened[0].0, picker_window());
        assert_eq!(app.opened[0].1.parent, Some(Window::MAIN));
        assert_eq!(app.windows, vec![picker_window()]);
        assert!(host.snapshot().is_some());
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);

        // Tray hide: the owned child is still listed until cpui processes the
        // close request, while closing=false for the app. Abort must drop the
        // internal draft; the next tick closes the child exactly once.
        host.abort();
        assert!(host.snapshot().is_none());
        assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
        assert_eq!(app.closed, vec![picker_window()]);
        assert_eq!(app.opened.len(), 1, "no reopen request after abort");
        assert!(app.windows.is_empty());
        assert!(host.snapshot().is_none());

        for _ in 0..3 {
            assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
        }
        assert_eq!(app.opened.len(), 1);
        assert_eq!(app.closed.len(), 1);
        assert!(app.focused.is_empty());
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);
        assert_eq!(sink.withdraw_calls, 0);
    }

    #[test]
    fn closing_tick_discards_choosing_draft_and_never_opens_or_enqueues() {
        let lifecycle = one_connected(23);
        let paths = vec![p("quit.bin")];
        let mut host = SendHost::new();
        let mut sink = FakeSink::new();
        let delivery = admit_main_window_drop(Window::MAIN, &paths).unwrap();
        assert_eq!(host.offer(delivery, &lifecycle), Ok(1));

        let mut app = RecordingApp::default();
        assert_eq!(host.tick(&mut app, &lifecycle, true, &mut sink), None);
        assert!(host.snapshot().is_none());
        assert!(app.opened.is_empty());
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);
        assert_eq!(sink.withdraw_calls, 0);

        // begin_quit/abort is durable even if a later frame is not closing.
        assert_eq!(host.tick(&mut app, &lifecycle, false, &mut sink), None);
        assert!(app.opened.is_empty());
        assert!(host.snapshot().is_none());
        assert_eq!(host.status_text(), NOTICE_NO_DRAFT);
        assert!(sink.calls.is_empty());
        assert_eq!(sink.owned_reads, 0);
    }

    #[test]
    fn abort_after_enqueue_preserves_read_only_owned_batch_tracking() {
        let lifecycle = one_connected(31);
        let paths = vec![p("keep-batch.bin")];
        let mut app = harness_for(lifecycle.clone(), &paths);
        let height = content_height(app.host.snapshot().unwrap());
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);
        let at = center(direct_send_rect(&app, KEY_A));
        let status = click_at(&mut ctx, &mut target, &mut app, at).expect("queued status");
        assert_eq!(status, NOTICE_QUEUED);
        assert_eq!(app.sink.calls.len(), 1);
        assert!(app.host.snapshot().is_none());
        assert!(app.host.picker.has_batch());
        let reads_before = app.sink.owned_reads;
        assert_eq!(
            reads_before, 0,
            "confirmation enqueue itself does not read queue ownership"
        );

        // Tray hide / quit cleanup after the explicit enqueue: there is no
        // draft to discard, and the owned batch must remain tracked.
        app.host.abort();
        assert!(app.host.snapshot().is_none());
        assert!(app.host.picker.has_batch());
        assert_eq!(app.host.status_text(), NOTICE_QUEUED);

        let mut windows = RecordingApp::default();
        assert_eq!(
            app.host
                .tick(&mut windows, &lifecycle, false, &mut app.sink),
            None
        );
        assert_eq!(app.sink.owned_reads, reads_before + 1);
        assert_eq!(app.sink.calls.len(), 1);
        assert_eq!(app.sink.withdraw_calls, 0);
        assert!(
            windows.opened.is_empty() && windows.focused.is_empty() && windows.closed.is_empty(),
            "no window request for an already closed picker tracking a batch"
        );
        assert!(app.host.snapshot().is_none());
        assert!(app.host.picker.has_batch());

        app.sink.mark(OwnedTicket(1), OwnedBatchState::Offered);
        assert_eq!(
            app.host
                .tick(&mut windows, &lifecycle, false, &mut app.sink),
            None
        );
        assert_eq!(app.sink.owned_reads, reads_before + 2);
        assert_eq!(app.host.status_text(), NOTICE_QUEUED);

        app.sink.mark(OwnedTicket(1), OwnedBatchState::Taken);
        let status = app
            .host
            .tick(&mut windows, &lifecycle, false, &mut app.sink)
            .expect("taken status update");
        assert_eq!(status, NOTICE_TAKEN);
        assert!(status.contains("尚未确认"));
        assert!(!status.contains("已发送") && !status.contains("成功"));
        assert_eq!(app.sink.owned_reads, reads_before + 3);
        assert_eq!(
            app.sink.calls.len(),
            1,
            "teardown/ticks never enqueue again"
        );
        assert_eq!(app.sink.withdraw_calls, 0, "teardown never withdraws");
        assert!(
            windows.opened.is_empty() && windows.closed.is_empty() && windows.focused.is_empty()
        );
        assert!(app.host.snapshot().is_none());
        assert!(
            app.host.picker.has_batch(),
            "batch stays available for neutral tracking"
        );
        assert_eq!(app.host.status_text(), NOTICE_TAKEN);
    }

    fn temp_delivery_file(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "hfx-direct-sendto-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("报告 一.txt");
        std::fs::write(&file, b"fixture").unwrap();
        (dir, file)
    }

    #[test]
    fn direct_sendto_target_confirms_only_the_named_connected_device_without_picker() {
        let (dir, file) = temp_delivery_file("named");
        let lifecycle = two_connected(41);
        let mut host = SendHost::new();
        let mut sink = FakeSink::new();
        let status = host
            .offer_sendto_target(
                vec![file.clone()],
                KEY_B,
                &lifecycle,
                SendControlFacts::default(),
                &mut sink,
            )
            .expect("direct send admitted");
        assert_eq!(status, NOTICE_QUEUED);
        assert_eq!(sink.calls, vec![(vec![file.clone()], KEY_B.to_owned())]);
        assert!(host.snapshot().is_none(), "no picker snapshot is kept");
        assert!(host.picker.has_batch());
        assert!(host
            .tick(&mut RecordingApp::default(), &lifecycle, false, &mut sink)
            .is_none());
        assert_eq!(sink.calls.len(), 1);

        // An active owned batch refuses a second direct request without enqueueing.
        let error = host
            .offer_sendto_target(
                vec![file.clone()],
                KEY_A,
                &lifecycle,
                SendControlFacts::default(),
                &mut sink,
            )
            .expect_err("second batch refused");
        assert!(error.contains("未开始发送"));
        assert_eq!(sink.calls.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_sendto_target_refuses_disconnected_or_busy_and_never_enqueues() {
        let (dir, file) = temp_delivery_file("refuse");
        let lifecycle = one_connected(42);
        let mut host = SendHost::new();
        let mut sink = FakeSink::new();
        let error = host
            .offer_sendto_target(
                vec![file.clone()],
                KEY_B,
                &lifecycle,
                SendControlFacts::default(),
                &mut sink,
            )
            .expect_err("disconnected target refused");
        assert!(error.contains("未连接"), "unexpected: {error}");
        assert!(sink.calls.is_empty());
        assert!(host.snapshot().is_none());
        assert!(!host.picker.has_batch());

        let busy = SendControlFacts {
            receiving: true,
            sending: false,
        };
        let error = host
            .offer_sendto_target(vec![file.clone()], KEY_A, &lifecycle, busy, &mut sink)
            .expect_err("busy receiver refused");
        assert!(error.contains("接收"), "unexpected: {error}");
        assert!(sink.calls.is_empty());
        assert!(host.snapshot().is_none());
        assert!(!host.picker.has_batch());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
