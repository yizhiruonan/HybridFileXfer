//! Pure CPUI transfer-window view for the locked tabbed Slint snapshot.
//!
//! Reference: C:/HFX/hfx-integ worktree ui/app.slint blob
//! a19276c53fc0da2abbc2919beec40a72d9332f3f, components TransferWindow
//! (2772-3048) and XferOperation (2191-2770), with HfxTheme tokens (34-142).
//!
//! This module only projects a host-owned TransferSnapshot and returns at most one
//! TransferAction intent per frame. It never samples bytes or time, never reads
//! control::* or PROGRESS, never cancels/pauses/starts anything, and never decides
//! that a transfer succeeded, was delivered, or deleted anything. In particular a
//! percent/fill/chart value is presentation data only: Done/Failed and their title
//! flags must be asserted by the host from evidence outside this view.
//!
//! Host contract:
//! - Supply a unique, stable OperationId per operation (for example device serial
//!   plus round start), not a row index. The view keys every block by that id.
//! - Supply Theme chosen from the host HfxTheme state (light/dark); nothing here
//!   reads the OS or CPUI global theme.
//! - Route returned intents through the existing guarded controller and the latest
//!   CancelAskWindow flow (separate cancel.rs). This view neither confirms nor
//!   commits a cancel. Closing the window is host-window-manager work and hides it.
//! - The view keeps no mutable business state; rebuild it every frame from the
//!   snapshot. Details is a window-wide bool owned by the snapshot/host.
//!
//! Minimal first implementation: all data rows, controls, segmented bar and the
//! expanded chart are drawn. The chart uses the shared fixed 1000x76 viewbox
//! outline supplied by the host. When the host turns the collapsed-bar flow on,
//! the view paints the locked Slint four-stop white gradient (#FFFFFF00 ->
//! #FFFFFF60 -> #FFFFFF60 -> #FFFFFF00 over 100 logical px), clipped to each
//! segment's filled width, exactly as XferOperation's band does. Supplying an
//! animated flow_on/flow is still the host's job; this view never samples time.
//! No cross-frame interpolation or animated leading-trapezoid is performed here.
//! Expanded chart style follows snapshot.sending_now: sending keeps the r24
//! completed-zone + clipped measured-curve painter; receiving draws a live
//! rate history with no progress-completed background, only the measured area
//! (green running, warning amber paused), its outline and the rate guide.

use cpui::accesskit::Role;
use cpui::{
    Align, Color, ColorStop, FillRule, Font, GradientShape, Key, Painter, Path, Rect, Sizing,
    Style, Ui,
};

/// Stable identity of one operation block.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OperationId(pub String);

impl OperationId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Stable composite key for a per-device round. The host supplies a round
    /// generation that increases when the same device starts a new operation.
    pub fn from_parts(serial: &str, round: u64) -> Self {
        Self(format!("{serial}#{round}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for OperationId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for OperationId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for OperationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Display state asserted by the host. No variant is derived from a percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpState {
    Running,
    Paused,
    Waiting,
    Done,
    Failed,
    /// An authoritative publisher reported an observed interruption. This is
    /// not remote acknowledgement, deletion or cancellation proof.
    Interrupted,
    /// The authoritative core explicitly acknowledged an active cancellation.
    /// It is a definite non-success end of this round (never 100% / done), with
    /// the local file disposition carried in the warning note.
    Cancelled,
    /// The host has no trustworthy terminal result (unconfirmed, stream loss,
    /// integrity failure or the engine generation ended before a finish).
    Uncertain,
}

/// One part of the collapsed segmented progress bar. Fractions relative to the
/// whole inner track: start and span 0..=1, filled 0..=1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransferSegment {
    pub start: f32,
    pub span: f32,
    pub filled: f32,
}

/// One expanded per-channel row, already formatted by the host.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelRow {
    pub name: String,
    pub amount: String,
    pub rate: String,
    pub percent: u8,
}

/// One operation block; mirrors the host-projected XferOp fields. Strings are
/// rendered verbatim. percent is display data (normally 0..=100), never evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct TransferOp {
    pub id: OperationId,
    pub state: OpState,
    pub action_text: String,
    pub percent: u8,
    pub detail_text: String,
    pub file_name: String,
    pub eta_text: String,
    pub remain_text: String,
    pub speed_text: String,
    pub fail_text: String,
    /// Host-provided real completed fraction 0..=1 (also carried as collapsed
    /// bar fill data in segments). Both directions use it for the same pale
    /// completed-progress background/grid split and to clip the solid speed
    /// area at real completion. Receiving positions each measured rate sample
    /// at the completed fraction when it was sampled, so at 77% both the pale
    /// backdrop and the solid area stop at 77%; the chart never looks full
    /// before bytes are complete (r31 user feedback "没传完就满进度").
    pub chart_fill: f32,
    /// Collapsed-bar highlight centre in whole-track units (0..=1 is the
    /// inner track; the host's enter/leave sweep may run slightly outside it).
    /// Only drawn while `flow_on` is true.
    pub flow: f32,
    pub flow_on: bool,
    pub segments: Vec<TransferSegment>,
    /// Causal speed curve in the fixed 1000x76 viewbox, y down. Both
    /// directions position samples on real completed progress x (0..=1000);
    /// y is the fixed-scale (64 MiB/s, sqrt) display rate measured at that
    /// moment. Never extrapolated or stretched to fill uncompleted width.
    pub curve: Vec<(f32, f32)>,
    /// Current-rate guide row in the same 0..=76 space (sending: fixed r24
    /// guide; receiving: rounded fixed-scale display rate / idle baseline).
    pub guide_y: f32,
    pub rows: Vec<ChannelRow>,
}

/// One frame of transfer-window state, all host-owned.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransferSnapshot {
    /// Stable per-device suffix, for example " · 小米 15", appended to title.
    pub title_suffix: String,
    /// Blocks in display order (usually active blocks then waiting blocks).
    pub ops: Vec<TransferOp>,
    /// One window-wide expanded/collapsed state.
    pub details: bool,
    /// Round-level host flags. These only choose wording; they never trigger actions.
    pub failed: bool,
    pub done: bool,
    pub ended_by_cancel: bool,
    /// Authoritative interruption was observed; never rendered as success.
    pub interrupted: bool,
    /// Terminal is neutral uncertainty (not confirmed success or failure).
    pub unconfirmed: bool,
    /// Direction for wording/accessibility and Cancel.sending. Both directions
    /// draw through the same chart painter (pale backdrop/grid plus solid area
    /// under the measured curve) on the same completed-progress x-axis, clipped
    /// to the real completed fraction.
    pub sending_now: bool,
    /// A cancel was already accepted for this round: hide non-failed cancel chips.
    pub cancelling: bool,
    /// Carried for host parity; not drawn, as in latest Slint.
    pub summary_text: String,
    /// Usable screen height in logical pixels, 0 when unknown.
    pub screen_h: i32,
}

impl TransferSnapshot {
    pub fn waiting_ops(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| op.state == OpState::Waiting)
            .count()
    }

    pub fn running_ops(&self) -> usize {
        self.ops.len().saturating_sub(self.waiting_ops())
    }

    pub fn failed_ops(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| op.state == OpState::Failed)
            .count()
    }

    /// Non-success authoritative terminal blocks that render one notice line.
    pub fn notice_ops(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| {
                matches!(
                    op.state,
                    OpState::Failed
                        | OpState::Interrupted
                        | OpState::Cancelled
                        | OpState::Uncertain
                )
            })
            .count()
    }

    /// Expanded rows taking 22px: only non-waiting blocks, placeholder counts as one.
    pub fn detail_rows(&self) -> usize {
        self.ops
            .iter()
            .filter(|op| op.state != OpState::Waiting)
            .map(|op| op.rows.len().max(1))
            .sum()
    }

    /// State prefix plus stable suffix, mirroring TransferWindow.state-title.
    pub fn title(&self) -> String {
        let waiting = self.waiting_ops();
        let running = self.running_ops();
        let state = if self.ops.len() <= 1 {
            if self.failed {
                "接收失败"
            } else if self.ended_by_cancel {
                "已取消"
            } else if self.interrupted {
                "已中断"
            } else if self.unconfirmed {
                "结果未确认"
            } else if self.done {
                "已完成"
            } else {
                "正在传输"
            }
            .to_owned()
        } else if waiting == 0 {
            format!("{} 个正在运行的操作", self.ops.len())
        } else if running == 0 {
            format!("{waiting} 个等待中")
        } else {
            format!("{running} 个正在运行，{waiting} 个等待中")
        };
        format!("{state}{}", self.title_suffix)
    }

    /// Full content height, matching the Slint raw-content-h and Rust height helper.
    pub fn content_height(&self) -> f32 {
        let waiting = self.waiting_ops();
        let normal = self.running_ops().max(1) as f32;
        let per_op = if self.details {
            OP_EXPANDED
        } else {
            OP_COLLAPSED
        };
        let rows_h = if self.details {
            self.detail_rows() as f32 * ROW_HEIGHT
        } else {
            0.0
        };
        let tail = if self.details {
            TAIL_EXPANDED
        } else {
            TAIL_COLLAPSED
        };
        normal * per_op
            + rows_h
            + waiting as f32 * WAITING_OP
            + self.notice_ops() as f32 * FAIL_LINE_HEIGHT
            + tail
    }

    pub fn height_cap(&self) -> f32 {
        if self.screen_h > 0 {
            self.screen_h as f32 - HEIGHT_CAP_SLACK
        } else {
            HEIGHT_CAP_FALLBACK
        }
    }

    /// Visible window height; content beyond it scrolls inside the panel.
    pub fn window_height(&self) -> f32 {
        self.content_height().min(self.height_cap())
    }
}

pub const OP_COLLAPSED: f32 = 114.0;
pub const OP_EXPANDED: f32 = 244.0;
pub const WAITING_OP: f32 = 114.0;
pub const ROW_HEIGHT: f32 = 22.0;
pub const FAIL_LINE_HEIGHT: f32 = 20.0;
pub const TAIL_COLLAPSED: f32 = 42.0;
pub const TAIL_EXPANDED: f32 = 53.0;
pub const HEIGHT_CAP_SLACK: f32 = 160.0;
pub const HEIGHT_CAP_FALLBACK: f32 = 720.0;
/// Preferred logical width of TransferWindow in latest Slint.
pub const TRANSFER_WINDOW_WIDTH: f32 = 460.0;

/// Intent returned to the host. The view never mutates the snapshot or engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferAction {
    /// Pause/resume chip of this operation was activated.
    TogglePause { op: OperationId },
    /// Window-wide details row was activated (never emitted when snapshot.done).
    ToggleDetails,
    /// Cancel chip of a non-failed operation. sending is the snapshot direction
    /// at the moment of the click; the host must capture and revalidate direction
    /// and target before opening/confirming cancellation.
    Cancel { op: OperationId, sending: bool },
    /// Failed block dismiss (or host window close): hide only, never cancel.
    Close,
}

/// Host-supplied colors for the view. Default values are the locked HfxTheme
/// light/dark tokens in ui/app.slint 34-116. Hosts may override fields freely.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransferTheme {
    pub surface: Color,
    pub text: Color,
    pub text_2: Color,
    pub text_3: Color,
    pub border: Color,
    pub border_strong: Color,
    pub track: Color,
    pub sunken_2: Color,
    pub hover_2: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub success_soft: Color,
    pub success_mid: Color,
    pub success_mid_2: Color,
    pub success_bright: Color,
}

impl TransferTheme {
    pub const fn for_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// Exact light values from HfxTheme.
    pub const fn light() -> Self {
        Self {
            surface: Color::hex(0xFBFBFB),
            text: Color::hex(0x1A1A1A),
            text_2: Color::hex(0x5F5F5F),
            text_3: Color::hex(0x8A8A8A),
            border: Color::hex(0xECECEC),
            border_strong: Color::hex(0xE4E4E4),
            track: Color::hex(0xE4E4E4),
            sunken_2: Color::hex(0xEEEEEE),
            hover_2: Color::hex(0xEEEEEE),
            success: Color::hex(0x0F7B0F),
            warning: Color::hex(0x9D5D00),
            danger: Color::hex(0xC42B1C),
            success_soft: Color::hex(0xCDEFD3),
            success_mid: Color::hex(0x8EDD7B),
            success_mid_2: Color::hex(0xA7E591),
            success_bright: Color::hex(0x06B025),
        }
    }

    /// Exact dark values from HfxTheme.
    pub const fn dark() -> Self {
        Self {
            surface: Color::hex(0x2B2B2B),
            text: Color::hex(0xFFFFFF),
            text_2: Color::hex(0xCFCFCF),
            text_3: Color::hex(0x9B9B9B),
            border: Color::hex(0x262626),
            border_strong: Color::hex(0x3A3A3A),
            track: Color::hex(0x3A3A3A),
            sunken_2: Color::hex(0x1C1C1C),
            hover_2: Color::hex(0x2E2E2E),
            success: Color::hex(0x6CCB5F),
            warning: Color::hex(0xFCE100),
            danger: Color::hex(0xFF99A4),
            success_soft: Color::hex(0x1E3A1A),
            success_mid: Color::hex(0x3E6B36),
            success_mid_2: Color::hex(0x4A7C40),
            success_bright: Color::hex(0x6CCB5F),
        }
    }
}

impl Default for TransferTheme {
    fn default() -> Self {
        Self::light()
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Probes {
    pub pause: Vec<(OperationId, Rect)>,
    pub cancel: Vec<(OperationId, Rect)>,
    pub close: Vec<(OperationId, Rect)>,
    pub details: Option<Rect>,
    /// Screen-space rect of the expanded speed-chart canvas.
    pub chart: Option<Rect>,
}

/// Stateless pure view. Kept as a type for host parity with the old CPUI port.
#[derive(Debug, Default)]
pub struct TransferView {
    #[cfg(test)]
    pub(crate) probes: Probes,
}

/// Which transfer controls a host has actually wired to real intent handling.
/// The pure view only chooses visibility from this capability; it never
/// pauses, resumes, cancels or starts anything itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransferControls {
    /// Locked default: both pause/resume and cancel chips are offered.
    All,
    /// Only pause/resume is wired to the host. Cancel is never drawn or
    /// emitted; a failed block still reports `TransferAction::Close`.
    PauseOnly,
    /// CPUI receive-only pilot: each control is offered only when the host
    /// reports that it is wired and attributable for this frame. `pause`
    /// follows the guarded pause/resume target; `cancel` is true only while
    /// the host can open a real confirmation for this exact live receive.
    /// The view still only returns a typed intent; it never cancels itself.
    Receive { pause: bool, cancel: bool },
    /// CPUI send progress: pause and cancel are independently wired only for
    /// the exact unique live send round. Both are typed intents; the view
    /// never touches control flags. Running/Paused/Raw-full/lossy snapshots
    /// are all non-terminal here, so cancel can remain reachable while pause
    /// is unavailable (raw bytes full or lossy without an owned pause).
    Send { pause: bool, cancel: bool },
    /// No transfer control is wired. Details and failed-block dismiss remain,
    /// while pause/resume and cancel chips stay hidden.
    ReadOnly,
}

impl TransferControls {
    fn allows_pause(self) -> bool {
        match self {
            Self::All | Self::PauseOnly => true,
            Self::Receive { pause, .. } => pause,
            Self::Send { pause, .. } => pause,
            Self::ReadOnly => false,
        }
    }

    fn allows_cancel(self) -> bool {
        match self {
            Self::All => true,
            Self::Receive { cancel, .. } => cancel,
            Self::Send { cancel, .. } => cancel,
            Self::PauseOnly | Self::ReadOnly => false,
        }
    }
}

impl TransferView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Draws the panel and returns at most one intent from this frame.
    /// This is the locked default: pause/resume and cancel are both offered.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &TransferSnapshot,
        theme: &TransferTheme,
    ) -> Option<TransferAction> {
        self.show_with_controls(ui, snapshot, theme, TransferControls::All)
    }

    /// Receive-only pilot entry: the host routes the pause/resume chip through
    /// `control::pause`, but cancel is not wired and must not be shown. The
    /// returned `TogglePause` is only an intent; the host revalidates it against
    /// the live receive before touching any control flag.
    pub(super) fn show_pause_only(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &TransferSnapshot,
        theme: &TransferTheme,
    ) -> Option<TransferAction> {
        self.show_with_controls(ui, snapshot, theme, TransferControls::PauseOnly)
    }

    /// Draws the panel with only the controls the host has wired. Earlier
    /// isolated hosts passed a bool to hide both pause and cancel; keep that
    /// safe state as `TransferControls::ReadOnly`. The CPUI receive host uses
    /// `TransferControls::Receive { pause, cancel }`, deciding each control
    /// independently from its guarded host state.
    pub(super) fn show_with_controls(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &TransferSnapshot,
        theme: &TransferTheme,
        controls: TransferControls,
    ) -> Option<TransferAction> {
        let mut action: Option<TransferAction> = None;
        #[cfg(test)]
        {
            self.probes = Probes::default();
        }
        #[cfg(test)]
        let probes = &mut self.probes;
        let th = *theme;
        let details = snapshot.details;
        let allow_pause = controls.allows_pause();
        let allow_cancel = controls.allows_cancel();

        ui.container(Style::stack().w_fill().h_fill().bg(th.surface))
            .children(|ui| {
                ui.scroll().w_fill().h_fill().children(|ui| {
                    for op in &snapshot.ops {
                        let waiting = op.state == OpState::Waiting;
                        let failed = op.state == OpState::Failed;
                        let paused = op.state == OpState::Paused;
                        let done = op.state == OpState::Done;
                        let interrupted = op.state == OpState::Interrupted;
                        let cancelled = op.state == OpState::Cancelled;
                        let uncertain = op.state == OpState::Uncertain;
                        let notice = failed || interrupted || cancelled || uncertain;

                        ui.key(op.id.as_str(), |ui| {
                            ui.container(Style::column().w_fill().gap(0.0))
                                .children(|ui| {
                                    ui.container(Style::column().w_fill().px(26.0).gap(0.0))
                                        .children(|ui| {
                                            gap(ui, 14.0);
                                            ui.container(
                                                Style::row().w_fill().h(20.0).items_center(),
                                            )
                                            .children(
                                                |ui| {
                                                    ui.text(op.action_text.as_str())
                                                        .text_size(14.0)
                                                        .text_color(th.text)
                                                        .line_height(20.0)
                                                        .truncate()
                                                        .w_fill();
                                                },
                                            );
                                            gap(ui, 6.0);
                                            ui.container(
                                                Style::row()
                                                    .w_fill()
                                                    .h(30.0)
                                                    .items_center()
                                                    .gap(6.0),
                                            )
                                            .children(
                                                |ui| {
                                                    if waiting {
                                                        ui.text("等待中")
                                                            .text_size(13.0)
                                                            .text_color(th.text_2)
                                                            .line_height(30.0);
                                                    } else {
                                                        ui.text(format!("{}%", op.percent))
                                                            .text_size(20.0)
                                                            .font_semibold()
                                                            .text_color(if failed {
                                                                th.danger
                                                            } else if interrupted
                                                                || cancelled
                                                                || uncertain
                                                            {
                                                                th.warning
                                                            } else if done {
                                                                th.success
                                                            } else {
                                                                th.text
                                                            })
                                                            .line_height(30.0);
                                                    }
                                                    ui.text(op.detail_text.as_str())
                                                        .text_size(12.0)
                                                        .text_color(th.text_2)
                                                        .line_height(30.0)
                                                        .truncate()
                                                        .w_fill();

                                                    if allow_pause
                                                        && (op.state == OpState::Running || paused)
                                                    {
                                                        let (width, label) = if paused {
                                                            (36.0, "继续")
                                                        } else {
                                                            (30.0, "暂停")
                                                        };
                                                        let resp = control_chip(
                                                            ui,
                                                            width,
                                                            label,
                                                            &th,
                                                            |p, w, t| {
                                                                if paused {
                                                                    let font = Font::ui(12.0);
                                                                    let x = (w - p
                                                                        .measure(font, "继续"))
                                                                        / 2.0;
                                                                    p.text(
                                                                        font,
                                                                        (x, 6.0),
                                                                        "继续",
                                                                        t.text,
                                                                    );
                                                                } else {
                                                                    for x in [10.0, 17.0] {
                                                                        p.rect(
                                                                            Rect::new(
                                                                                x, 8.0, 3.0, 12.0,
                                                                            ),
                                                                            t.text,
                                                                        );
                                                                    }
                                                                }
                                                            },
                                                        );
                                                        if chip_activated(ui, &resp) {
                                                            action =
                                                                Some(TransferAction::TogglePause {
                                                                    op: op.id.clone(),
                                                                });
                                                        }
                                                        #[cfg(test)]
                                                        {
                                                            probes
                                                                .pause
                                                                .push((op.id.clone(), resp.rect()));
                                                        }
                                                    }

                                                    let show_close = notice;
                                                    let show_cancel = allow_cancel
                                                        && !notice
                                                        && !done
                                                        && !waiting
                                                        && !snapshot.cancelling;
                                                    let show_close_now = show_close
                                                        && !waiting
                                                        && !done
                                                        && !snapshot.cancelling;
                                                    if show_close_now || show_cancel {
                                                        let label = if failed {
                                                            "关闭失败提示"
                                                        } else if interrupted
                                                            || cancelled
                                                            || uncertain
                                                        {
                                                            "关闭接收结果提示"
                                                        } else if snapshot.sending_now {
                                                            "取消发送"
                                                        } else {
                                                            "取消接收"
                                                        };
                                                        let resp = control_chip(
                                                            ui,
                                                            30.0,
                                                            label,
                                                            &th,
                                                            |p, w, t| {
                                                                let font = Font::ui(18.0);
                                                                let x = (w - p.measure(font, "×"))
                                                                    / 2.0;
                                                                p.text(font, (x, 1.0), "×", t.text);
                                                            },
                                                        );
                                                        if chip_activated(ui, &resp) {
                                                            action = Some(if notice {
                                                                TransferAction::Close
                                                            } else {
                                                                TransferAction::Cancel {
                                                                    op: op.id.clone(),
                                                                    sending: snapshot.sending_now,
                                                                }
                                                            });
                                                        }
                                                        #[cfg(test)]
                                                        {
                                                            if notice {
                                                                probes.close.push((
                                                                    op.id.clone(),
                                                                    resp.rect(),
                                                                ));
                                                            } else {
                                                                probes.cancel.push((
                                                                    op.id.clone(),
                                                                    resp.rect(),
                                                                ));
                                                            }
                                                        }
                                                    }
                                                },
                                            );

                                            if notice {
                                                ui.container(
                                                    Style::row().w_fill().h(20.0).items_center(),
                                                )
                                                .children(|ui| {
                                                    ui.text(op.fail_text.as_str())
                                                        .text_size(12.0)
                                                        .text_color(if failed {
                                                            th.danger
                                                        } else {
                                                            th.warning
                                                        })
                                                        .line_height(20.0)
                                                        .truncate()
                                                        .w_fill();
                                                });
                                            }

                                            if !details || waiting {
                                                gap(ui, 13.0);
                                                ui.canvas(Sizing::FILL, 15.0)
                                                    .aria_label(format!("进度 {}%", op.percent))
                                                    .paint(|p| paint_progress(p, op, paused, &th));
                                                gap(ui, 15.0);
                                            } else {
                                                gap(ui, 13.0);
                                            }
                                        });

                                    ui.container(Style::row().w_fill().h(1.0).bg(th.border))
                                        .children(|_| {});

                                    if details && !waiting {
                                        ui.container(Style::column().w_fill().px(26.0).gap(0.0))
                                            .children(|ui| {
                                                gap(ui, 10.0);
                                                for line in [
                                                    format!("名称：{}", op.file_name),
                                                    format!("剩余时间：{}", op.eta_text),
                                                    format!("剩余项目：{}", op.remain_text),
                                                ] {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .h(18.0)
                                                            .items_center(),
                                                    )
                                                    .children(|ui| {
                                                        ui.text(line)
                                                            .text_size(12.0)
                                                            .text_color(th.text)
                                                            .line_height(18.0)
                                                            .truncate()
                                                            .w_fill();
                                                    });
                                                }
                                                gap(ui, 8.0);

                                                ui.container(
                                                    Style::column()
                                                        .w_fill()
                                                        .h(80.0)
                                                        .bg(th.border_strong)
                                                        .p(1.0),
                                                )
                                                .children(|ui| {
                                                    ui.container(
                                                        Style::column()
                                                            .w_fill()
                                                            .h_fill()
                                                            .bg(th.track)
                                                            .p(1.0),
                                                    )
                                                    .children(|ui| {
                                                        ui.canvas(Sizing::FILL, 76.0)
                                                            .pointer_events_none()
                                                            .aria_label("传输速度曲线")
                                                            .paint(|p| {
                                                                #[cfg(test)]
                                                                {
                                                                    probes.chart =
                                                                        Some(p.response().rect());
                                                                }
                                                                paint_chart(p, op, &th);
                                                            });
                                                    });
                                                });
                                                gap(ui, 8.0);

                                                if op.rows.is_empty() {
                                                    ui.container(
                                                        Style::row()
                                                            .w_fill()
                                                            .h(22.0)
                                                            .items_center(),
                                                    )
                                                    .children(|ui| {
                                                        ui.text("这一轮还没有分通道数据")
                                                            .text_size(12.0)
                                                            .text_color(th.text_3)
                                                            .line_height(22.0);
                                                    });
                                                } else {
                                                    for row in &op.rows {
                                                        ui.container(
                                                            Style::row()
                                                                .w_fill()
                                                                .h(22.0)
                                                                .gap(14.0)
                                                                .items_center(),
                                                        )
                                                        .children(|ui| {
                                                            ui.text(row.name.as_str())
                                                                .text_size(12.0)
                                                                .text_color(th.text)
                                                                .w(110.0)
                                                                .truncate();
                                                            ui.text(row.amount.as_str())
                                                                .text_size(12.0)
                                                                .text_color(th.text)
                                                                .w_fill()
                                                                .truncate();
                                                            ui.text(row.rate.as_str())
                                                                .text_size(12.0)
                                                                .text_color(th.text)
                                                                .w(78.0)
                                                                .text_align(Align::End)
                                                                .truncate();
                                                            ui.text(format!("{}%", row.percent))
                                                                .text_size(12.0)
                                                                .text_color(th.text_2)
                                                                .w(44.0)
                                                                .text_align(Align::End);
                                                        });
                                                    }
                                                }
                                            });
                                    }
                                });
                        });
                    }

                    ui.container(Style::column().w_fill().gap(0.0))
                        .children(|ui| {
                            if details {
                                gap(ui, 10.0);
                                ui.container(Style::row().w_fill().h(1.0).bg(th.border))
                                    .children(|_| {});
                            }
                            gap(ui, 10.0);
                            ui.container(Style::row().w_fill().px(26.0).gap(0.0))
                                .children(|ui| {
                                    let label = if details {
                                        "简略信息"
                                    } else {
                                        "详细信息"
                                    };
                                    if snapshot.done {
                                        ui.canvas(Sizing::FILL, 22.0)
                                            .pointer_events_none()
                                            .aria_label(label)
                                            .paint(|p| paint_details_row(p, details, &th));
                                    } else {
                                        let resp = ui
                                            .canvas(Sizing::FILL, 22.0)
                                            .keys(&[Key::Enter, Key::Space])
                                            .aria_role(Role::Button)
                                            .aria_label(label)
                                            .paint(|p| paint_details_row(p, details, &th));
                                        if chip_activated(ui, &resp) {
                                            action = Some(TransferAction::ToggleDetails);
                                        }
                                        #[cfg(test)]
                                        {
                                            probes.details = Some(resp.rect());
                                        }
                                    }
                                });
                            gap(ui, 10.0);
                        });
                });
            });

        action
    }
}

fn gap(ui: &mut Ui<'_>, height: f32) {
    ui.container(Style::row().w_fill().h(height))
        .children(|_| {});
}

fn chip_activated(ui: &Ui<'_>, resp: &cpui::Response) -> bool {
    resp.clicked() || ui.key_pressed_on(resp, Key::Enter) || ui.key_pressed_on(resp, Key::Space)
}

fn control_chip(
    ui: &mut Ui<'_>,
    width: f32,
    label: &str,
    theme: &TransferTheme,
    draw: impl FnOnce(&mut Painter<'_>, f32, &TransferTheme),
) -> cpui::Response {
    let th = *theme;
    ui.canvas(width, 28.0)
        .keys(&[Key::Enter, Key::Space])
        .rounded(4.0)
        .aria_role(Role::Button)
        .aria_label(label)
        .paint(|p| {
            if p.response().hovered() || p.response().pressed() {
                p.rounded(Rect::new(0.0, 0.0, width, 28.0), 4.0, th.hover_2);
            }
            draw(p, width, &th);
        })
}

/// Locked Slint `chevron` Path element box inside the 22px details row:
/// `x: 3px; y: 8px; width: 12px; height: 6px; viewbox 0 0 12 6`.
const DETAILS_CHEVRON_X: f32 = 3.0;
const DETAILS_CHEVRON_Y: f32 = 8.0;
/// Locked Slint `Text` origin inside the same row (`x: 24px`, 12px font on a
/// 22px row, vertically centered; CPUI's text origin puts the line box at y=3).
const DETAILS_LABEL_X: f32 = 24.0;
const DETAILS_LABEL_Y: f32 = 3.0;

/// The locked Slint chevron commands translated from the element's 12x6
/// viewbox (scaled 1:1) into row coordinates:
/// * expanded (`details == true`, ∧): `M 1 5 L 6 0.5 L 11 5`
/// * collapsed (`details == false`, ∨): `M 1 0.5 L 6 5 L 11 0.5`
///
/// Both Slint and CPUI centre the 1px stroke on the path and extend round caps
/// half a stroke width past its endpoints, so the only translation is the
/// element's own `+3, +8`; no extra half-pixel shift is added here.
fn details_chevron_points(details: bool) -> [(f32, f32); 3] {
    // First/third command y and the middle (tip) command y in viewbox units.
    let (end_y, tip_y) = if details { (5.0, 0.5) } else { (0.5, 5.0) };
    [
        (DETAILS_CHEVRON_X + 1.0, DETAILS_CHEVRON_Y + end_y),
        (DETAILS_CHEVRON_X + 6.0, DETAILS_CHEVRON_Y + tip_y),
        (DETAILS_CHEVRON_X + 11.0, DETAILS_CHEVRON_Y + end_y),
    ]
}

fn paint_details_row(p: &mut Painter<'_>, details: bool, theme: &TransferTheme) {
    let (w, h) = p.size();
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let [start, tip, end] = details_chevron_points(details);
    let mut chevron = Path::new();
    chevron.move_to(start.0, start.1);
    chevron.line_to(tip.0, tip.1);
    chevron.line_to(end.0, end.1);
    p.stroke_path(
        &chevron,
        cpui::StrokeStyle::new(1.0)
            .cap(cpui::LineCap::Round)
            .join(cpui::LineJoin::Round),
        theme.text,
    );
    let label = if details {
        "简略信息"
    } else {
        "详细信息"
    };
    p.text(
        Font::ui(12.0),
        (DETAILS_LABEL_X, DETAILS_LABEL_Y),
        label,
        theme.text,
    );
}

/// Locked Slint XferOperation glow band: 100 logical px wide, one sweep across
/// the whole bar (not one per segment). The band is painted white at these
/// alphas and clipped to whichever segment's filled piece it is passing.
const FLOW_BAND_PX: f32 = 100.0;
/// Peak of Slint's #60 alpha in the `#FFFFFF60` middle stops (96 / 255).
const FLOW_PEAK_ALPHA: f32 = 96.0 / 255.0;
/// Slint hides the band when the filled piece is not wider than 8px.
const FLOW_MIN_FILLED_W: f32 = 8.0;

/// Geometry and gradient stops for one segment's visible slice of the flow
/// band. `flow` is not clamped here: the host sweeps the band from outside the
/// left edge of the filled bar to outside its right edge, so it can be briefly
/// negative or greater than one while off-track and simply stay invisible.
fn flow_band(
    flow: f32,
    inner_w: f32,
    piece_x: f32,
    fill_w: f32,
    inner_h: f32,
    canvas_w: f32,
) -> Option<(Rect, Vec<ColorStop>)> {
    if !flow.is_finite() || fill_w <= FLOW_MIN_FILLED_W || inner_w <= 0.0 {
        return None;
    }
    let band_left = 1.0 + inner_w * flow - FLOW_BAND_PX / 2.0;
    let band_right = band_left + FLOW_BAND_PX;
    let left = band_left.max(piece_x).max(1.0);
    let right = band_right.min(piece_x + fill_w).min(canvas_w - 1.0);
    if right <= left {
        return None;
    }
    Some((
        Rect::new(left, 1.0, right - left, inner_h),
        flow_band_stops(band_left, left, right),
    ))
}

/// Slint gradient, left to right over the 100px band: transparent white at 0%,
/// #60 white at 40%, #60 white at 60%, transparent white at 100%. The visible
/// slice keeps the parent band's coordinates, so entering/leaving feathers are
/// preserved instead of being stretched across the clipped piece.
fn flow_band_stops(band_left: f32, left: f32, right: f32) -> Vec<ColorStop> {
    let span = right - left;
    if span <= 0.0 || !band_left.is_finite() {
        return Vec::new();
    }
    let peak = FLOW_PEAK_ALPHA;
    let alpha_at = |p: f32| -> f32 {
        if p <= 0.0 || p >= 1.0 {
            0.0
        } else if p <= 0.4 {
            peak * (p / 0.4)
        } else if p <= 0.6 {
            peak
        } else {
            peak * ((1.0 - p) / 0.4)
        }
    };
    let p_left = ((left - band_left) / FLOW_BAND_PX).clamp(0.0, 1.0);
    let p_right = ((right - band_left) / FLOW_BAND_PX).clamp(0.0, 1.0);
    let mut positions = [p_left, 0.0, 0.0, 0.0, p_right, 0.0];
    let mut count = 1;
    for knot in [0.4_f32, 0.6] {
        if knot > p_left && knot < p_right {
            positions[count] = knot;
            count += 1;
        }
    }
    positions[count] = p_right;
    count += 1;
    let white = Color::hex(0xFFFFFF);
    let mut stops = Vec::with_capacity(count);
    for &p in &positions[..count] {
        let at = ((p - p_left) / (p_right - p_left)).clamp(0.0, 1.0);
        stops.push(ColorStop::new(white.alpha(alpha_at(p)), at));
    }
    stops
}

/// Canvas painter for the 15px-high collapsed segmented bar.
fn paint_progress(p: &mut Painter<'_>, op: &TransferOp, paused: bool, theme: &TransferTheme) {
    let (w, h) = p.size();
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    p.rect(Rect::new(0.0, 0.0, w, h), theme.track);
    p.rect(Rect::new(0.0, 0.0, w, 1.0), theme.border_strong);
    p.rect(Rect::new(0.0, h - 1.0, w, 1.0), theme.border_strong);
    p.rect(Rect::new(0.0, 0.0, 1.0, h), theme.border_strong);
    p.rect(Rect::new(w - 1.0, 0.0, 1.0, h), theme.border_strong);
    let inner_w = (w - 2.0).max(0.0);
    let inner_h = (h - 2.0).max(0.0);
    if inner_h <= 0.0 {
        return;
    }
    let fill_color = if paused {
        theme.warning
    } else {
        match op.state {
            OpState::Failed => theme.danger,
            OpState::Interrupted | OpState::Cancelled | OpState::Uncertain => theme.warning,
            _ => theme.success,
        }
    };
    for seg in &op.segments {
        let start = seg.start.clamp(0.0, 1.0);
        let span = seg.span.clamp(0.0, 1.0);
        let filled = seg.filled.clamp(0.0, 1.0);
        let piece_x = 1.0 + inner_w * start;
        let piece_w = inner_w * span;
        let fill_w = piece_w * filled;
        if fill_w <= 0.0 {
            continue;
        }
        p.rect(Rect::new(piece_x, 1.0, fill_w, inner_h), fill_color);
        if op.flow_on {
            if let Some((rect, stops)) = flow_band(op.flow, inner_w, piece_x, fill_w, inner_h, w) {
                p.fill_gradient(rect, 0.0, GradientShape::Linear(90.0), &stops);
            }
        }
    }
    for seg in &op.segments {
        if seg.start > 0.0001 {
            let x = 1.0 + inner_w * seg.start.clamp(0.0, 1.0);
            p.rect(Rect::new(x, 1.0, 1.0, inner_h), theme.sunken_2);
        }
    }
}

/// Shared expanded speed chart for both sending and receiving windows.
///
/// Both directions use the same completed-progress x-axis: `op.chart_fill` is
/// the real completed byte fraction and sizes the pale backdrop/grid and the
/// maximum extent of the solid rate area (the curve is clipped to it). For
/// receiving, the measured rate samples are positioned by the completed
/// fraction at sampling time in pilot_receive; their heights are real measured
/// speeds, never fabricated or time-stretched. Thus at 77% both the backdrop
/// and the solid area stop at 77%, and the chart cannot look full before the
/// transfer really completes. Sending keeps the r24 sampled curve semantics.
/// Paused freezes the same shape recoloured amber; the ink current-rate guide
/// and label stay on top across the full width.
fn paint_chart(p: &mut Painter<'_>, op: &TransferOp, theme: &TransferTheme) {
    let (w, h) = p.size();
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let h = h.min(CHART_VIEW_H);
    let fill = op.chart_fill.clamp(0.0, 1.0);
    let clip_x = fill * CHART_VIEW_W;
    let backdrop = w * fill;
    p.rect(Rect::new(0.0, 0.0, w, h), theme.surface);
    if backdrop > 0.0 {
        p.rect(Rect::new(0.0, 0.0, backdrop, h), theme.success_mid_2);
    }
    for i in 0..9 {
        let x = w * (i + 1) as f32 / 10.0;
        if x < backdrop {
            let end = (x + 1.0).min(backdrop);
            p.rect(Rect::new(x, 0.0, end - x, h), theme.success_mid);
        } else if x > backdrop {
            p.rect(Rect::new(x, 0.0, 1.0, h), theme.success_soft);
        }
    }
    for y in [15.0_f32, 30.0, 46.0, 61.0] {
        if y >= h {
            continue;
        }
        if backdrop > 0.0 {
            p.rect(Rect::new(0.0, y, backdrop, 1.0), theme.success_mid);
        }
        if backdrop < w {
            p.rect(
                Rect::new(backdrop, y, w - backdrop, 1.0),
                theme.success_soft,
            );
        }
    }
    if let Some(area) = clipped_area_path(&op.curve, w / CHART_VIEW_W, clip_x, h / CHART_VIEW_H) {
        let color = if op.state == OpState::Paused {
            theme.warning
        } else {
            theme.success_bright
        };
        p.fill_path(&area, FillRule::NonZero, color);
    }
    let guide = op.guide_y.clamp(0.0, (h - 1.0).max(0.0));
    p.rect(Rect::new(0.0, guide, w, 1.0), theme.text);
    if !op.speed_text.is_empty() {
        let font = Font::ui(12.0);
        let text_w = p.measure(font, op.speed_text.as_str());
        let x = (w - 6.0 - text_w).max(0.0);
        let y = (guide - 24.0).clamp(0.0, (h - 16.0).max(0.0));
        p.text(font, (x, y), op.speed_text.as_str(), theme.text);
    }
}

const CHART_VIEW_W: f32 = 1000.0;
const CHART_VIEW_H: f32 = 76.0;
const CHART_BOTTOM: f32 = 76.0;

fn clipped_outline(points: &[(f32, f32)], clip_x: f32) -> Vec<(f32, f32)> {
    let Some(&(first_x, _)) = points.first() else {
        return Vec::new();
    };
    let mut poly = Vec::with_capacity(points.len() + 2);
    poly.push((first_x.clamp(0.0, CHART_VIEW_W), CHART_BOTTOM));
    for &(x, y) in points {
        poly.push((x.clamp(0.0, CHART_VIEW_W), y.clamp(0.0, CHART_BOTTOM)));
    }
    let last_x = points.last().map_or(first_x, |&(x, _)| x);
    poly.push((last_x.clamp(0.0, CHART_VIEW_W), CHART_BOTTOM));
    let mut out = Vec::with_capacity(poly.len() + 1);
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let (a_in, b_in) = (a.0 <= clip_x, b.0 <= clip_x);
        if a_in {
            out.push(a);
        }
        if a_in != b_in {
            let t = (clip_x - a.0) / (b.0 - a.0);
            let y = a.1 + (b.1 - a.1) * t;
            out.push((clip_x, y.clamp(0.0, CHART_BOTTOM)));
        }
    }
    out.dedup();
    out
}

fn clipped_area_path(points: &[(f32, f32)], sx: f32, clip_x: f32, sy: f32) -> Option<Path> {
    if clip_x <= 0.0 || sx <= 0.0 || sy <= 0.0 {
        return None;
    }
    let clipped: Vec<(f32, f32)> = if points
        .iter()
        .any(|&(x, _)| x.clamp(0.0, CHART_VIEW_W) > clip_x)
    {
        clipped_outline(points, clip_x)
    } else {
        let &(first_x, _) = points.first()?;
        let mut poly = Vec::with_capacity(points.len() + 2);
        poly.push((first_x.clamp(0.0, CHART_VIEW_W), CHART_BOTTOM));
        for &(x, y) in points {
            poly.push((x.clamp(0.0, CHART_VIEW_W), y.clamp(0.0, CHART_BOTTOM)));
        }
        let last_x = points.last().map_or(first_x, |&(x, _)| x);
        poly.push((last_x.clamp(0.0, CHART_VIEW_W), CHART_BOTTOM));
        poly
    };
    if clipped.len() < 3 {
        return None;
    }
    let mut area = Path::new();
    area.move_to(clipped[0].0 * sx, clipped[0].1 * sy);
    for &(x, y) in &clipped[1..] {
        area.line_to(x * sx, y * sy);
    }
    area.close();
    Some(area)
}

/// Stateless convenience wrapper around TransferView::show.
pub fn show(
    ui: &mut Ui<'_>,
    snapshot: &TransferSnapshot,
    theme: &TransferTheme,
) -> Option<TransferAction> {
    TransferView::default().show(ui, snapshot, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(id: &str, state: OpState) -> TransferOp {
        TransferOp {
            id: OperationId::new(id),
            state,
            action_text: "sample.bin（1.0 MB）".to_owned(),
            percent: 42,
            detail_text: "440.0 KB / 1.0 MB · 1.0 MB/s".to_owned(),
            file_name: "sample.bin".to_owned(),
            eta_text: "1 秒".to_owned(),
            remain_text: "1 (600.0 KB)".to_owned(),
            speed_text: "速度: 1.0 MB/s".to_owned(),
            fail_text: String::new(),
            chart_fill: 0.42,
            flow: 0.5,
            flow_on: state == OpState::Running,
            segments: vec![TransferSegment {
                start: 0.0,
                span: 1.0,
                filled: 0.42,
            }],
            curve: vec![(0.0, 70.0), (420.0, 30.0)],
            guide_y: 30.0,
            rows: Vec::new(),
        }
    }

    fn snap(ops: Vec<TransferOp>) -> TransferSnapshot {
        TransferSnapshot {
            ops,
            ..TransferSnapshot::default()
        }
    }

    #[test]
    fn title_matches_latest_single_plural_cancel_and_failure_rules() {
        let mut s = snap(vec![]);
        assert_eq!(s.title(), "正在传输");
        s.title_suffix = " · 小米 15".to_owned();
        assert_eq!(s.title(), "正在传输 · 小米 15");
        s.done = true;
        assert_eq!(s.title(), "已完成 · 小米 15");
        s.ended_by_cancel = true;
        assert_eq!(s.title(), "已取消 · 小米 15");
        s.failed = true;
        assert_eq!(s.title(), "接收失败 · 小米 15");

        s.title_suffix.clear();
        s.failed = false;
        s.done = false;
        s.ended_by_cancel = false;
        s.ops = vec![
            op("a", OpState::Running),
            op("b", OpState::Waiting),
            op("c", OpState::Waiting),
        ];
        assert_eq!(s.title(), "1 个正在运行，2 个等待中");
        s.ops = vec![op("a", OpState::Waiting), op("b", OpState::Waiting)];
        assert_eq!(s.title(), "2 个等待中");
        s.ops.push(op("c", OpState::Paused));
        assert_eq!(s.title(), "1 个正在运行，2 个等待中");
        // Two non-waiting blocks (and no top-level terminal flag): plural running title.
        s.ops = vec![op("d", OpState::Running), op("e", OpState::Paused)];
        assert_eq!(s.waiting_ops(), 0);
        assert_eq!(s.title(), "2 个正在运行的操作");
    }

    #[test]
    fn percent_and_fill_never_infer_done_or_success() {
        let mut a = op("1024:42", OpState::Running);
        a.percent = 100;
        a.chart_fill = 1.0;
        a.segments[0].filled = 1.0;
        a.detail_text = "1.0 MB / 1.0 MB · 0 KB/s".to_owned();
        let s = snap(vec![a]);
        assert!(!s.done);
        assert_eq!(s.title(), "正在传输");
        // A block's Done state and a non-100 percent do not set the window-level flag.
        let mut a = op("x", OpState::Done);
        a.percent = 37;
        let mut s = snap(vec![a]);
        assert!(!s.done);
        assert_eq!(s.title(), "正在传输");
        // Only the host-asserted window flag chooses the terminal title, regardless of percent.
        s.done = true;
        assert_eq!(s.title(), "已完成");
    }

    #[test]
    fn heights_match_latest_formula_and_cap() {
        let mut s = snap(vec![op("a", OpState::Running)]);
        assert_eq!(s.content_height(), 156.0);
        s.details = true;
        assert_eq!(s.content_height(), 319.0);
        s.ops[0].rows = vec![ChannelRow {
            name: "1. USB_ADB".into(),
            amount: "a".into(),
            rate: "已完成".into(),
            percent: 100,
        }];
        // One real row takes the same 22px as the zero-row placeholder.
        assert_eq!(s.content_height(), 319.0);
        s.ops.push(op("b", OpState::Waiting));
        assert_eq!(s.content_height(), 244.0 + 22.0 + 114.0 + 53.0);
        s.screen_h = 700;
        assert_eq!(s.height_cap(), 540.0);
        assert_eq!(s.window_height(), 433.0);
        s.screen_h = 0;
        assert_eq!(s.height_cap(), 720.0);
        assert_eq!(s.window_height(), 433.0);
        s.failed = true;
        s.ops[0].state = OpState::Failed;
        assert_eq!(s.content_height(), 453.0);
    }

    #[test]
    fn waiting_blocks_never_count_as_running_and_placeholder_counts_as_row() {
        let s = snap(vec![
            op("a", OpState::Waiting),
            op("b", OpState::Running),
            op("c", OpState::Running),
        ]);
        assert_eq!(s.waiting_ops(), 1);
        assert_eq!(s.running_ops(), 2);
        assert_eq!(s.detail_rows(), 2);
        let mut expanded = s;
        expanded.details = true;
        assert_eq!(
            expanded.content_height(),
            2.0 * 244.0 + 2.0 * 22.0 + 114.0 + 53.0
        );
    }

    #[test]
    fn theme_defaults_follow_locked_hfx_tokens_and_host_can_choose_dark() {
        let light = TransferTheme::light();
        let dark = TransferTheme::dark();
        assert_eq!(light.surface, Color::hex(0xFBFBFB));
        assert_eq!(light.track, Color::hex(0xE4E4E4));
        assert_eq!(light.text, Color::hex(0x1A1A1A));
        assert_eq!(dark.surface, Color::hex(0x2B2B2B));
        assert_eq!(dark.warning, Color::hex(0xFCE100));
        assert_eq!(TransferTheme::for_dark(true), dark);
        assert_eq!(TransferTheme::for_dark(false), light);
        assert_eq!(TransferTheme::default(), light);
    }

    #[test]
    fn operation_id_is_stable_and_distinct_per_device_round() {
        assert_eq!(OperationId::from_parts("1024:42", 7).as_str(), "1024:42#7");
        assert_ne!(
            OperationId::from_parts("1024:42", 7),
            OperationId::from_parts("1024:42", 8)
        );
        assert_eq!(OperationId::from("fixed").to_string(), "fixed");
    }

    #[test]
    fn chart_clip_keeps_fixed_viewbox_and_interpolates_crossing_edge() {
        let pts = [(100.0, 20.0), (300.0, 60.0), (500.0, 10.0)];
        assert!(clipped_area_path(&pts, 0.42, 0.0, 1.0).is_none());
        assert!(clipped_area_path(&pts, 0.42, 200.0, 1.0).is_some());
        let clipped = clipped_outline(&pts, 200.0);
        let crossing = clipped
            .iter()
            .find(|(x, _)| *x == 200.0)
            .copied()
            .expect("crossing point");
        // Linear interpolation on (100,20)->(300,60) at x=200 (t=0.5): y=40.
        assert!((crossing.1 - 40.0).abs() < 0.001);
        assert!(clipped.iter().all(|(x, _)| *x <= 200.0));
        assert!(clipped.iter().all(|(_, y)| (0.0..=76.0).contains(y)));
    }

    fn close_to(actual: f32, expected: f32, what: &str) {
        assert!(
            (actual - expected).abs() < 0.0001,
            "{what}: {actual} != {expected}"
        );
    }

    #[test]
    fn flow_band_matches_locked_four_stop_gradient_and_uses_filled_width_gate() {
        let peak = 96.0 / 255.0;
        let white = Color::hex(0xFFFFFF);
        // A full 100px band from x=100..200 inside a wide filled piece.
        let flow = 149.0 / 406.0;
        let (rect, stops) =
            flow_band(flow, 406.0, 100.0, 300.0, 13.0, 408.0).expect("band inside the piece");
        close_to(rect.x, 100.0, "band left");
        close_to(rect.w, 100.0, "band width");
        close_to(rect.y, 1.0, "band top");
        close_to(rect.h, 13.0, "band inner height");
        assert_eq!(
            stops.len(),
            4,
            "transparent, #60 plateau start/end, transparent"
        );
        for (stop, at) in stops.iter().zip([0.0, 0.4, 0.6, 1.0]) {
            close_to(stop.at, at, "gradient stop position");
        }
        close_to(stops[0].color.a, 0.0, "0% alpha");
        close_to(stops[1].color.a, peak, "40% alpha");
        close_to(stops[2].color.a, peak, "60% alpha");
        close_to(stops[3].color.a, 0.0, "100% alpha");
        assert!(
            stops.iter().all(|stop| stop.color.r == white.r
                && stop.color.g == white.g
                && stop.color.b == white.b),
            "the glow is white, only its alpha changes"
        );
        assert!((peak - 0.3764706).abs() < 0.000001);

        // Only the visible slice is painted, but its stops keep the parent
        // band's coordinates: the right feather is not stretched to full width.
        let (_, right_feather) =
            flow_band(flow, 406.0, 100.0, 62.0, 13.0, 408.0).expect("slice crossing the feather");
        // Visible x=100..162 is p=0..0.62: 0%, 40%, 60%, then 62% alpha.
        assert_eq!(right_feather.len(), 4);
        close_to(right_feather[1].at, 0.4 / 0.62, "40% knot in the slice");
        close_to(right_feather[2].at, 0.6 / 0.62, "60% knot in the slice");
        close_to(right_feather[2].color.a, peak, "plateau end alpha");
        close_to(right_feather[3].at, 1.0, "slice end");
        close_to(
            right_feather[3].color.a,
            peak * (1.0 - 0.62) / 0.4,
            "62% alpha",
        );
        // Strictly inside 40%..60% avoids comparing floats at a knot boundary.
        let plateau = flow_band_stops(100.0, 142.0, 158.0);
        assert_eq!(plateau.len(), 2, "mid-slice is the solid #60 plateau");
        close_to(plateau[0].at, 0.0, "plateau slice start");
        close_to(plateau[1].at, 1.0, "plateau slice end");
        close_to(plateau[0].color.a, peak, "plateau left alpha");
        close_to(plateau[1].color.a, peak, "plateau right alpha");
        let entering = flow_band_stops(0.0, 25.0, 75.0);
        assert_eq!(entering.len(), 4);
        close_to(
            entering[1].at,
            0.3,
            "40% alpha plateau start inside the slice",
        );
        close_to(
            entering[2].at,
            0.7,
            "60% alpha plateau end inside the slice",
        );
        close_to(entering[1].color.a, peak, "40% knot keeps peak alpha");
        close_to(entering[2].color.a, peak, "60% knot keeps peak alpha");
        close_to(entering[0].color.a, peak * 0.25 / 0.4, "25% alpha");
        close_to(entering[0].at, 0.0, "entry slice start");
        close_to(entering[3].color.a, peak * 0.25 / 0.4, "75% alpha");
        close_to(entering[3].at, 1.0, "entry slice end");

        // Locked Slint: visible = flow_on && piece.width > 8px. piece.width is
        // the filled width, not the whole span of the segment.
        assert!(
            flow_band(0.0, 406.0, 1.0, 8.0, 13.0, 408.0).is_none(),
            "an 8px filled sliver is not lit"
        );
        assert!(
            flow_band(0.0, 406.0, 1.0, 8.01, 13.0, 408.0).is_some(),
            "just over 8px of real fill can show the band"
        );
        // The host sweep enters from outside the left edge and leaves past the
        // right edge; until it touches the filled piece there is nothing to draw.
        assert!(flow_band(-1.0, 406.0, 1.0, 30.0, 13.0, 408.0).is_none());
        assert!(flow_band(2.0, 406.0, 1.0, 30.0, 13.0, 408.0).is_none());
        let (_, stops) = flow_band(0.0, 406.0, 1.0, 12.0, 13.0, 408.0)
            .expect("band entering the first filled piece");
        assert_eq!(stops.len(), 3);
        assert!(stops
            .iter()
            .all(|stop| stop.color.a >= 0.0 && stop.color.a <= peak + 1e-5));
    }

    struct Harness {
        view: TransferView,
        snapshot: TransferSnapshot,
        theme: TransferTheme,
        action: Option<TransferAction>,
        controls: TransferControls,
    }

    impl Harness {
        fn new(snapshot: TransferSnapshot) -> Self {
            Self {
                view: TransferView::new(),
                snapshot,
                theme: TransferTheme::light(),
                action: None,
                controls: TransferControls::All,
            }
        }

        fn pause_only(snapshot: TransferSnapshot) -> Self {
            Self {
                controls: TransferControls::PauseOnly,
                ..Self::new(snapshot)
            }
        }

        fn read_only(snapshot: TransferSnapshot) -> Self {
            Self {
                controls: TransferControls::ReadOnly,
                ..Self::new(snapshot)
            }
        }

        fn receive(snapshot: TransferSnapshot, pause: bool, cancel: bool) -> Self {
            Self {
                controls: TransferControls::Receive { pause, cancel },
                ..Self::new(snapshot)
            }
        }

        fn send(snapshot: TransferSnapshot, pause: bool, cancel: bool) -> Self {
            Self {
                controls: TransferControls::Send { pause, cancel },
                ..Self::new(snapshot)
            }
        }
    }

    impl cpui::App for Harness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let action = match self.controls {
                TransferControls::All => self.view.show(ui, &self.snapshot, &self.theme),
                TransferControls::PauseOnly => {
                    self.view.show_pause_only(ui, &self.snapshot, &self.theme)
                }
                controls @ (TransferControls::ReadOnly
                | TransferControls::Receive { .. }
                | TransferControls::Send { .. }) => {
                    self.view
                        .show_with_controls(ui, &self.snapshot, &self.theme, controls)
                }
            };
            if let Some(action) = action {
                self.action = Some(action);
            }
        }
    }

    fn offscreen(height: f32) -> (cpui::Context, cpui::Offscreen) {
        let target = cpui::Offscreen::new(TRANSFER_WINDOW_WIDTH, height, 1.0)
            .expect("CPUI offscreen renderer needs a usable system font");
        (cpui::Context::new(cpui::Theme::light()), target)
    }

    fn draw(ctx: &mut cpui::Context, target: &mut cpui::Offscreen, app: &mut Harness) {
        ctx.frame(target, app);
    }

    fn center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    fn click_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut Harness,
        at: (f32, f32),
    ) -> Option<TransferAction> {
        app.action = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        draw(ctx, target, app);
        assert!(app.action.is_none(), "a press alone must not act");
        ctx.input.released = true;
        ctx.input.down = false;
        draw(ctx, target, app);
        ctx.input.released = false;
        ctx.input.pointer = None;
        draw(ctx, target, app);
        app.action.take()
    }

    #[test]
    fn pause_chip_targets_stable_operation_id_across_reorder() {
        let a = op("1024:42#7", OpState::Running);
        let b = op("1024:42#8", OpState::Running);
        let mut app = Harness::new(snap(vec![a.clone(), b.clone()]));
        // Both collapsed blocks plus the footer need 270 logical px. A 160px
        // viewport clips the second row's pause chip outside the hit area.
        let full_height = app.snapshot.window_height();
        assert_eq!(full_height, 270.0);
        let (mut ctx, mut target) = offscreen(full_height);
        draw(&mut ctx, &mut target, &mut app);
        let rect_b = app
            .view
            .probes
            .pause
            .iter()
            .find(|(id, _)| id == &b.id)
            .expect("pause B")
            .1;
        // Sanity check that the pause canvas itself completes clicks before reorder.
        let before = click_at(&mut ctx, &mut target, &mut app, center(rect_b));
        assert_eq!(
            before,
            Some(TransferAction::TogglePause { op: b.id.clone() })
        );
        // Reorder while both stable keys stay present: the old B position now
        // belongs to A, so an action there must carry A's stable id, not B's.
        app.snapshot.ops.swap(0, 1);
        // Response::rect() is the previous pass's laid-out rectangle. The first
        // draw after swapping lays out the new order; a second draw lets the
        // probes read that new layout instead of the old A-top / B-bottom rects.
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.pause[0].0, b.id);
        assert_eq!(app.view.probes.pause[1].0, a.id);
        let rect_a_after = app
            .view
            .probes
            .pause
            .iter()
            .find(|(id, _)| id == &a.id)
            .expect("pause A after reorder")
            .1;
        assert_eq!(rect_a_after, rect_b);
        let got = click_at(&mut ctx, &mut target, &mut app, center(rect_b));
        assert_eq!(got, Some(TransferAction::TogglePause { op: a.id.clone() }));
    }

    #[test]
    fn failed_dismiss_is_close_never_cancel_and_done_hides_chips() {
        let mut bad = op("bad", OpState::Failed);
        bad.fail_text = "校验不一致".to_owned();
        let mut done = op("done", OpState::Done);
        done.percent = 100;
        let mut app = Harness::new(snap(vec![bad, done]));
        let (mut ctx, mut target) = offscreen(200.0);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            app.view.probes.cancel.len(),
            0,
            "done or failed blocks never emit Cancel"
        );
        let close = app.view.probes.close.first().expect("failed close chip").1;
        assert!(
            app.view.probes.pause.is_empty(),
            "failed and done offer no pause"
        );
        let got = click_at(&mut ctx, &mut target, &mut app, center(close));
        assert_eq!(got, Some(TransferAction::Close));
    }

    #[test]
    fn cancel_sends_clicked_op_and_snapshot_direction_only_as_intent() {
        let mut a = op("recv-1", OpState::Running);
        a.percent = 100; // still not evidence; host state stays Running
        let mut app = Harness::new(snap(vec![a]));
        let (mut ctx, mut target) = offscreen(160.0);
        draw(&mut ctx, &mut target, &mut app);
        let c = app.view.probes.cancel.first().expect("cancel chip").1;
        let before = app.snapshot.clone();
        let got = click_at(&mut ctx, &mut target, &mut app, center(c));
        assert_eq!(
            got,
            Some(TransferAction::Cancel {
                op: OperationId::new("recv-1"),
                sending: false
            })
        );
        assert_eq!(
            app.snapshot, before,
            "view returned an intent without mutating state"
        );
    }

    #[test]
    fn cancelling_hides_cancel_chip_and_details_emit_only_while_not_done() {
        let mut s = snap(vec![op("a", OpState::Running)]);
        s.cancelling = true;
        s.details = true;
        let mut app = Harness::new(s);
        let (mut ctx, mut target) = offscreen(400.0);
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.probes.cancel.is_empty());
        let d = app.view.probes.details.expect("details row");
        let got = click_at(&mut ctx, &mut target, &mut app, center(d));
        assert_eq!(got, Some(TransferAction::ToggleDetails));
        app.snapshot.done = true;
        draw(&mut ctx, &mut target, &mut app);
        assert!(
            app.view.probes.details.is_none(),
            "done window details row is inert"
        );
        app.snapshot.done = false;
        app.snapshot.cancelling = false;
        app.snapshot.ops[0].state = OpState::Done;
        draw(&mut ctx, &mut target, &mut app);
        assert!(
            app.view.probes.cancel.is_empty(),
            "done block hides normal cancel"
        );
    }

    #[test]
    fn keyboard_activation_uses_button_name_and_never_press_only() {
        let mut app = Harness::new(snap(vec![op("a", OpState::Running)]));
        let (mut ctx, mut target) = offscreen(160.0);
        draw(&mut ctx, &mut target, &mut app);
        let names: Vec<String> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(_, n)| n.label().map(str::to_owned))
            .collect();
        assert!(
            names.iter().any(|s| s.contains("暂停")),
            "pause chip is named"
        );
        assert!(
            names.iter().any(|s| s.contains("取消接收")),
            "receive cancel chip is named"
        );
        let _ = &mut ctx;
        let _ = &mut target;
    }

    fn accessibility_labels(ctx: &cpui::Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect()
    }

    #[test]
    fn pause_only_follows_real_state_between_pause_and_resume_and_never_exposes_cancel() {
        let running = op("recv#1", OpState::Running);
        let mut app = Harness::pause_only(snap(vec![running]));
        let height = app.snapshot.window_height();
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);

        // Running: one 暂停 chip, never the unwired cancel chip.
        assert_eq!(app.view.probes.pause.len(), 1);
        assert!(
            app.view.probes.cancel.is_empty(),
            "PauseOnly must not render a cancel chip"
        );
        let labels = accessibility_labels(&ctx);
        assert!(
            labels.iter().any(|label| label == "暂停"),
            "running chip is named 暂停: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label.contains("取消")),
            "no cancel control is announced: {labels:?}"
        );
        let pause = app.view.probes.pause[0].1;
        let before = app.snapshot.clone();
        let got = click_at(&mut ctx, &mut target, &mut app, center(pause));
        assert_eq!(
            got,
            Some(TransferAction::TogglePause {
                op: OperationId::new("recv#1")
            })
        );
        assert_eq!(
            app.snapshot, before,
            "the view only returns an intent; the host owns the control flag"
        );

        // The host projects real paused state into the next snapshot: the same
        // operation now shows 继续 and clicking again is another TogglePause.
        app.snapshot.ops[0].state = OpState::Paused;
        // Response::rect() reports the previous pass's laid-out rectangle, so
        // draw twice before using the widened 36px resume chip's rect.
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            app.view.probes.pause.len(),
            1,
            "a paused block keeps one resume chip"
        );
        assert!(app.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(
            labels.iter().any(|label| label == "继续"),
            "paused chip is named 继续: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label == "暂停"),
            "paused block must not still announce 暂停: {labels:?}"
        );
        let resume = app.view.probes.pause[0].1;
        assert_ne!(resume.w, pause.w, "resume chip widens from 30 to 36");
        let got = click_at(&mut ctx, &mut target, &mut app, center(resume));
        assert_eq!(
            got,
            Some(TransferAction::TogglePause {
                op: OperationId::new("recv#1")
            })
        );
        assert_eq!(
            app.snapshot.ops[0].state,
            OpState::Paused,
            "returning resume intent never mutates the display state"
        );

        // Host applies control::pause(false) and projects Running again.
        app.snapshot.ops[0].state = OpState::Running;
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.pause.len(), 1);
        assert!(app.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(labels.iter().any(|label| label == "暂停"));
        let running_again = app.view.probes.pause[0].1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(running_again));
        assert_eq!(
            got,
            Some(TransferAction::TogglePause {
                op: OperationId::new("recv#1")
            })
        );
    }

    #[test]
    fn pause_only_keeps_failed_dismiss_as_close_without_pause_or_cancel() {
        let mut bad = op("bad#1", OpState::Failed);
        bad.fail_text = "校验不一致".to_owned();
        let mut app = Harness::pause_only(snap(vec![bad]));
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.probes.pause.is_empty(), "failed offers no pause");
        assert!(
            app.view.probes.cancel.is_empty(),
            "PauseOnly never offers cancel"
        );
        let close = app.view.probes.close.first().expect("failed dismiss").1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(close));
        assert_eq!(got, Some(TransferAction::Close));
    }

    #[test]
    fn read_only_hides_pause_and_cancel_but_keeps_details_working() {
        let mut app = Harness::read_only(snap(vec![op("recv#1", OpState::Running)]));
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        assert!(
            app.view.probes.pause.is_empty(),
            "no pause chip while the host reports it cannot route pause"
        );
        assert!(app.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(!labels.iter().any(|label| label.contains("暂停")));
        assert!(!labels.iter().any(|label| label.contains("取消")));
        let details = app.view.probes.details.expect("details row remains");
        let got = click_at(&mut ctx, &mut target, &mut app, center(details));
        assert_eq!(got, Some(TransferAction::ToggleDetails));
    }

    /// Mirrors the early isolated host's details state: the view returns at
    /// most one intent, and only ToggleDetails mutates the host-owned bool.
    struct ToggleHost {
        view: TransferView,
        snapshot: TransferSnapshot,
        theme: TransferTheme,
        toggles: usize,
        resizes: usize,
        last_height: f32,
    }

    impl ToggleHost {
        fn new(snapshot: TransferSnapshot) -> Self {
            let last_height = snapshot.window_height().max(128.0);
            Self {
                view: TransferView::new(),
                snapshot,
                theme: TransferTheme::light(),
                toggles: 0,
                resizes: 0,
                last_height,
            }
        }
    }

    impl cpui::App for ToggleHost {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            if let Some(action) = self.view.show(ui, &self.snapshot, &self.theme) {
                if matches!(action, TransferAction::ToggleDetails) {
                    self.snapshot.details = !self.snapshot.details;
                    self.toggles += 1;
                    ui.request_repaint();
                    let height = self.snapshot.window_height().max(128.0);
                    if (height - self.last_height).abs() > 0.5 {
                        self.last_height = height;
                        self.resizes += 1;
                        ui.set_window_size(ui.window_size().0.max(TRANSFER_WINDOW_WIDTH), height);
                    }
                }
            }
        }
    }

    #[test]
    fn details_toggle_fires_once_per_completed_click_and_periodic_frames_never_flip_it() {
        let mut host = ToggleHost::new(snap(vec![op("a6eb08a5#1", OpState::Running)]));
        assert!(
            !host.snapshot.details,
            "a fresh receive window starts collapsed"
        );
        let collapsed = host.snapshot.window_height().max(128.0);
        assert_eq!(collapsed, 156.0);
        let (mut ctx, mut target) = offscreen(collapsed);
        ctx.frame(&mut target, &mut host);
        ctx.frame(&mut target, &mut host);
        let details = host.view.probes.details.expect("collapsed details row");
        let at = center(details);

        // Hovering and periodic rebuilds are not activation.
        ctx.input.pointer = Some(at);
        for _ in 0..8 {
            ctx.frame(&mut target, &mut host);
        }
        assert_eq!(host.toggles, 0);
        assert!(!host.snapshot.details);

        // Holding the press is not a click either, no matter how many frames
        // repaint while the button is down.
        ctx.input.pressed = true;
        ctx.input.down = true;
        for _ in 0..3 {
            ctx.frame(&mut target, &mut host);
        }
        assert_eq!(host.toggles, 0, "press alone must not toggle");
        assert!(!host.snapshot.details);

        // One release on the pressed row toggles exactly once, even though the
        // host mutates state, calls request_repaint and asks for a new size in
        // that same frame (CPUI runs further passes for the click).
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut target, &mut host);
        ctx.input.released = false;
        assert_eq!(host.toggles, 1, "one completed click = one ToggleDetails");
        assert!(host.snapshot.details);
        assert_eq!(host.resizes, 1);
        let expanded = host.snapshot.window_height().max(128.0);
        assert_eq!(expanded, 319.0);

        // Real native host resizes the window to 319px. Reproduce the expanded
        // viewport and keep drawing periodic update frames with the pointer
        // resting on the old click point and then on the new footer row.
        let mut tall = cpui::Offscreen::new(TRANSFER_WINDOW_WIDTH, expanded, 1.0)
            .expect("CPUI offscreen renderer needs a usable system font");
        for _ in 0..6 {
            ctx.frame(&mut tall, &mut host);
        }
        let expanded_details = host.view.probes.details.expect("expanded details row");
        ctx.input.pointer = Some(center(expanded_details));
        for _ in 0..12 {
            ctx.frame(&mut tall, &mut host);
        }
        assert_eq!(
            host.toggles, 1,
            "periodic frames do not re-activate details"
        );
        assert!(host.snapshot.details);
        assert_eq!(host.resizes, 1, "height stays 319 while expanded");

        // A second real completed click on the expanded footer collapses once.
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut tall, &mut host);
        assert_eq!(host.toggles, 1, "press alone stays inert while expanded");
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut tall, &mut host);
        ctx.input.released = false;
        ctx.input.pointer = None;
        assert_eq!(host.toggles, 2);
        assert!(!host.snapshot.details);
        assert_eq!(host.resizes, 2);
        for _ in 0..8 {
            ctx.frame(&mut tall, &mut host);
        }
        assert_eq!(
            host.toggles, 2,
            "idle frames after collapsing do not bounce"
        );
        assert!(!host.snapshot.details);
    }

    #[test]
    fn receive_capability_offers_pause_and_cancel_only_as_typed_intents() {
        let running = op("recv#1", OpState::Running);
        let mut app = Harness::receive(snap(vec![running]), true, true);
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.pause.len(), 1);
        assert_eq!(app.view.probes.cancel.len(), 1);
        let labels = accessibility_labels(&ctx);
        assert!(labels.iter().any(|label| label == "暂停"));
        assert!(labels.iter().any(|label| label == "取消接收"));

        let before = app.snapshot.clone();
        let cancel = app.view.probes.cancel[0].1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(cancel));
        assert_eq!(
            got,
            Some(TransferAction::Cancel {
                op: OperationId::new("recv#1"),
                sending: false
            }),
            "the receive host gets a typed cancel request, not a committed cancel"
        );
        assert_eq!(
            app.snapshot, before,
            "opening a confirmation is host work; the view never mutates the snapshot"
        );

        // With only pause attributed by the host, the same live block must not
        // draw or announce a cancel control.
        let mut pause_only =
            Harness::receive(snap(vec![op("recv#1", OpState::Running)]), true, false);
        let (mut ctx2, mut target2) = offscreen(pause_only.snapshot.window_height());
        draw(&mut ctx2, &mut target2, &mut pause_only);
        draw(&mut ctx2, &mut target2, &mut pause_only);
        assert_eq!(pause_only.view.probes.pause.len(), 1);
        assert!(pause_only.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx2);
        assert!(labels.iter().any(|label| label == "暂停"));
        assert!(!labels.iter().any(|label| label.contains("取消")));
        let pause = center(pause_only.view.probes.pause[0].1);
        let got = click_at(&mut ctx2, &mut target2, &mut pause_only, pause);
        assert_eq!(
            got,
            Some(TransferAction::TogglePause {
                op: OperationId::new("recv#1")
            })
        );
    }

    #[test]
    fn receive_capability_keeps_cancel_while_paused_and_withdraws_it_when_cancelling() {
        let paused = Harness::receive(snap(vec![op("recv#1", OpState::Paused)]), true, true);
        let mut app = paused;
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.pause.len(), 1);
        assert_eq!(app.view.probes.cancel.len(), 1);
        let labels = accessibility_labels(&ctx);
        assert!(labels.iter().any(|label| label == "继续"));
        assert!(labels.iter().any(|label| label == "取消接收"));
        let cancel = app.view.probes.cancel[0].1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(cancel));
        assert_eq!(
            got,
            Some(TransferAction::Cancel {
                op: OperationId::new("recv#1"),
                sending: false
            }),
            "cancelling a paused receive is offered; the core decides how to unwind it"
        );

        // Once the host projects an accepted cancel, that round offers neither
        // the cancel nor the pause/resume chip. The view asserts no terminal state.
        let mut accepting = snap(vec![op("recv#1", OpState::Running)]);
        accepting.cancelling = true;
        assert!(!accepting.done && !accepting.failed && !accepting.ended_by_cancel);
        let mut app = Harness::receive(accepting, false, false);
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.probes.pause.is_empty());
        assert!(app.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(!labels
            .iter()
            .any(|label| label == "暂停" || label.contains("取消")));
        assert!(
            app.view.probes.details.is_some(),
            "details stays usable while cancelling"
        );
    }

    #[test]
    fn details_chevron_points_translate_locked_slint_path_by_three_and_eight() {
        assert_eq!((DETAILS_CHEVRON_X, DETAILS_CHEVRON_Y), (3.0, 8.0));
        // Expanded ∧: M 1 5 L 6 0.5 L 11 5 inside Path(x=3,y=8).
        assert_eq!(
            details_chevron_points(true),
            [(4.0, 13.0), (9.0, 8.5), (14.0, 13.0)]
        );
        // Collapsed ∨: M 1 0.5 L 6 5 L 11 0.5 inside the same element box.
        assert_eq!(
            details_chevron_points(false),
            [(4.0, 8.5), (9.0, 13.0), (14.0, 8.5)]
        );
        // The label keeps its locked x=24 origin and stays vertically centred:
        // CPUI's 16px line box for 12px text starts at y=3 inside the 22px row.
        assert_eq!((DETAILS_LABEL_X, DETAILS_LABEL_Y), (24.0, 3.0));
        assert!((DETAILS_LABEL_Y - (ROW_HEIGHT - 16.0) / 2.0).abs() < 0.001);
    }

    /// Bounding box of ink (#1A1A1A over #FBFBFB) inside a details-row-local
    /// horizontal slice of the last offscreen frame, as logical pixel indices.
    /// The threshold keeps anti-aliased round-cap edge pixels but ignores the
    /// light surface background.
    fn dark_ink_bounds(
        target: &cpui::Offscreen,
        row: Rect,
        local_x: std::ops::RangeInclusive<i32>,
    ) -> Option<(i32, i32, i32, i32)> {
        let shot = target.snapshot();
        let left = row.x.round() as i32;
        let top = row.y.round() as i32;
        let row_w = row.w.round() as i32;
        let row_h = row.h.round() as i32;
        let mut bounds: Option<(i32, i32, i32, i32)> = None;
        for ly in 0..row_h {
            for lx in local_x.clone() {
                if lx < 0 || lx >= row_w {
                    continue;
                }
                let px = (left + lx) as u32;
                let py = (top + ly) as u32;
                assert!(
                    px < shot.width && py < shot.height,
                    "details ink ({px},{py}) outside offscreen {}x{}",
                    shot.width,
                    shot.height
                );
                let argb = shot.pixels[(py * shot.width + px) as usize];
                let (r, g, b) = ((argb >> 16) & 0xff, (argb >> 8) & 0xff, argb & 0xff);
                if r < 230 && g < 230 && b < 230 {
                    bounds = Some(match bounds {
                        None => (lx, lx, ly, ly),
                        Some((x0, x1, y0, y1)) => (x0.min(lx), x1.max(lx), y0.min(ly), y1.max(ly)),
                    });
                }
            }
        }
        bounds
    }

    #[test]
    fn details_row_paints_chevron_at_locked_offset_in_both_states() {
        for details in [false, true] {
            let mut s = snap(vec![op("recv#1", OpState::Running)]);
            s.details = details;
            let mut app = Harness::new(s);
            let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
            draw(&mut ctx, &mut target, &mut app);
            draw(&mut ctx, &mut target, &mut app);
            let row = app.view.probes.details.expect("details row");
            assert!(
                (row.h - ROW_HEIGHT).abs() < 0.001,
                "details row is 22px high: {row:?}"
            );

            // Chevron ink only: the label is drawn from x=24 and never reaches
            // the first 21 logical pixels of the row.
            let (min_x, max_x, min_y, max_y) =
                dark_ink_bounds(&target, row, 0..=20).expect("chevron ink left of the label");
            // Locked 1px round-capped path at x=3+1..3+11: stroke and half-
            // stroke caps put the ink at x 3.5..14.5 and y 8.0..13.5, covering
            // pixel columns 3..=14 and rows 8..=13. The old untranslated
            // geometry (x 0.5..11.5, y 0..5.5) is columns 0..=11, rows 0..=5
            // and fails every bound below.
            assert!(
                (3..=4).contains(&min_x),
                "details={details}: chevron left ink column {min_x} must be ~3.5, not the old ~0.5"
            );
            assert!(
                (13..=14).contains(&max_x),
                "details={details}: chevron right ink column {max_x} must be ~14.5, not the old ~11.5"
            );
            assert!(
                (8..=9).contains(&min_y),
                "details={details}: chevron top ink row {min_y} must be ~8, not the old ~0"
            );
            assert!(
                (12..=13).contains(&max_y),
                "details={details}: chevron bottom ink row {max_y} must be ~13.5, not the old ~5.5"
            );
            // Pixel centres are index + 0.5: columns 3..=14 centre on x=9.0.
            let center_x = (min_x + max_x + 1) as f32 / 2.0;
            assert!(
                (center_x - 9.0).abs() <= 0.75,
                "details={details}: chevron must stay centred on x=3+6=9, got {center_x}"
            );
            let center_y = (min_y + max_y + 1) as f32 / 2.0;
            assert!(
                (center_y - 10.75).abs() <= 0.75,
                "details={details}: chevron must sit at y 8..13.5 around 10.75, got {center_y}"
            );

            // Orientation: expanded is ∧ with the apex at top-centre; collapsed
            // is ∨ with the apex at bottom-centre. Both use the same element box.
            let centre = dark_ink_bounds(&target, row, 8..=10).expect("chevron centre ink");
            let sides = dark_ink_bounds(&target, row, 3..=4).expect("chevron side ink");
            if details {
                assert!(
                    centre.2 <= 9,
                    "expanded ∧ apex must be at the top centre, got {centre:?}"
                );
                assert!(
                    sides.2 >= 11,
                    "expanded ∧ arms must descend to the sides, got {sides:?}"
                );
            } else {
                assert!(
                    sides.2 <= 9,
                    "collapsed ∨ ends must start at the top sides, got {sides:?}"
                );
                assert!(
                    centre.3 >= 11,
                    "collapsed ∨ apex must be at the bottom centre, got {centre:?}"
                );
            }

            // Label ink stays right of the chevron, starting at the locked x=24
            // origin and vertically centred inside the 22px row.
            let row_w = row.w.round() as i32;
            let (label_l, label_r, label_t, label_b) =
                dark_ink_bounds(&target, row, 21..=row_w - 1).expect("label ink");
            assert!(
                label_l >= 22 && (label_l - 24).abs() <= 3,
                "details={details}: label ink must begin at its locked x=24 origin, got {label_l}"
            );
            assert!(
                label_r - label_l >= 36,
                "details={details}: four 12px CJK glyphs must keep their full label width: {label_l}..{label_r}"
            );
            assert!(
                max_x + 6 <= label_l,
                "details={details}: chevron right ink {max_x} must stay clear of label ink at {label_l}"
            );
            assert!(
                label_t >= 2 && label_b <= 19,
                "details={details}: label ink {label_t}..{label_b} must stay inside the 22px row"
            );
            let label_center = (label_t + label_b) as f32 / 2.0;
            assert!(
                (label_center - 11.0).abs() <= 2.0,
                "details={details}: label must remain vertically centred in the 22px row, got {label_center}"
            );
        }
    }

    #[test]
    fn interrupted_and_uncertain_terminals_show_warning_note_and_offer_only_close() {
        for (state, title) in [
            (OpState::Interrupted, "已中断 · device"),
            (OpState::Uncertain, "结果未确认 · device"),
        ] {
            let mut terminal = op("receipt/3/7/device", state);
            terminal.percent = 42;
            terminal.flow = 0.3;
            terminal.flow_on = true;
            terminal.fail_text = "未确认远端状态".to_owned();
            let mut snapshot = snap(vec![terminal]);
            snapshot.title_suffix = " · device".to_owned();
            if state == OpState::Interrupted {
                snapshot.interrupted = true;
            } else {
                snapshot.unconfirmed = true;
            }
            assert_eq!(snapshot.title(), title);
            assert_eq!(snapshot.notice_ops(), 1);
            assert_eq!(snapshot.failed_ops(), 0);
            assert_eq!(snapshot.content_height(), 114.0 + 20.0 + 42.0);
            // Even if the host offered both capabilities, terminal state hides
            // pause/cancel; only Close (local dismiss) is emitted.
            let mut app = Harness::receive(snapshot, true, true);
            let (mut ctx, mut target) = offscreen(200.0);
            draw(&mut ctx, &mut target, &mut app);
            assert!(app.view.probes.pause.is_empty());
            assert!(app.view.probes.cancel.is_empty());
            let close = app
                .view
                .probes
                .close
                .first()
                .expect("terminal close chip")
                .1;
            let got = click_at(&mut ctx, &mut target, &mut app, center(close));
            assert_eq!(got, Some(TransferAction::Close));
        }
    }

    #[test]
    fn explicit_cancelled_terminal_is_acknowledged_with_cancel_title_and_only_close() {
        let mut terminal = op("receipt/3/7/device", OpState::Cancelled);
        terminal.action_text = "已取消接收".to_owned();
        terminal.detail_text = "已取消接收".to_owned();
        terminal.fail_text = "已按「不保留」收尾，未完成文件不保留".to_owned();
        terminal.percent = 42;
        terminal.flow = 0.3;
        terminal.flow_on = true;
        let mut snapshot = snap(vec![terminal]);
        snapshot.title_suffix = " · device".to_owned();
        snapshot.ended_by_cancel = true;
        assert_eq!(snapshot.title(), "已取消 · device");
        assert_eq!(snapshot.notice_ops(), 1);
        assert_eq!(snapshot.failed_ops(), 0);
        assert_eq!(snapshot.running_ops(), 1);
        // Same layout budget as other terminal warning notes, never Done.
        assert_eq!(snapshot.content_height(), 114.0 + 20.0 + 42.0);
        let mut app = Harness::receive(snapshot, true, true);
        let (mut ctx, mut target) = offscreen(200.0);
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.probes.pause.is_empty());
        assert!(app.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(
            labels.iter().any(|label| label == "关闭接收结果提示"),
            "cancelled terminal offers only a local close chip: {labels:?}"
        );
        assert!(!labels.iter().any(|label| label.contains("未确认")));
        let close = app
            .view
            .probes
            .close
            .first()
            .expect("cancelled terminal close chip")
            .1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(close));
        assert_eq!(got, Some(TransferAction::Close));
    }

    #[test]
    fn send_controls_offer_wired_pause_and_cancel_as_separate_typed_intents() {
        let mut running = op("send#1", OpState::Running);
        running.action_text = "正在发送到 phone-key · 1 个文件".to_owned();
        let mut snapshot = snap(vec![running]);
        snapshot.sending_now = true;
        let mut app = Harness::send(snapshot, true, true);
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.pause.len(), 1);
        assert_eq!(app.view.probes.cancel.len(), 1);
        let labels = accessibility_labels(&ctx);
        assert!(labels.iter().any(|label| label == "暂停"), "{labels:?}");
        assert!(labels.iter().any(|label| label == "取消发送"), "{labels:?}");
        assert!(!labels.iter().any(|label| label.contains("取消接收")));

        let cancel = app.view.probes.cancel[0].1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(cancel));
        assert_eq!(
            got,
            Some(TransferAction::Cancel {
                op: OperationId::new("send#1"),
                sending: true,
            }),
            "cancel click is only a typed request carrying send direction"
        );
        draw(&mut ctx, &mut target, &mut app);
        let pause = app.view.probes.pause[0].1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(pause));
        assert_eq!(
            got,
            Some(TransferAction::TogglePause {
                op: OperationId::new("send#1"),
            })
        );
        assert_eq!(app.snapshot.ops[0].state, OpState::Running);

        // Real paused projection keeps both independent controls: Resume and Cancel.
        app.snapshot.ops[0].state = OpState::Paused;
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.pause.len(), 1);
        assert_eq!(app.view.probes.cancel.len(), 1);
        let labels = accessibility_labels(&ctx);
        assert!(labels.iter().any(|label| label == "继续"), "{labels:?}");
        assert!(labels.iter().any(|label| label == "取消发送"), "{labels:?}");
        let cancel = app.view.probes.cancel[0].1;
        let got = click_at(&mut ctx, &mut target, &mut app, center(cancel));
        assert_eq!(
            got,
            Some(TransferAction::Cancel {
                op: OperationId::new("send#1"),
                sending: true,
            })
        );
    }

    #[test]
    fn send_controls_show_each_wired_chip_independently_and_hide_both_when_unwired() {
        let mut base = snap(vec![op("send#2", OpState::Running)]);
        base.sending_now = true;
        // Pause unavailable (e.g. raw-full/lossy running), cancel still reachable.
        let mut cancel_only = Harness::send(base.clone(), false, true);
        let (mut ctx, mut target) = offscreen(cancel_only.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut cancel_only);
        assert!(cancel_only.view.probes.pause.is_empty());
        assert_eq!(cancel_only.view.probes.cancel.len(), 1);
        let labels = accessibility_labels(&ctx);
        assert!(!labels
            .iter()
            .any(|label| label == "暂停" || label == "继续"));
        assert!(labels.iter().any(|label| label == "取消发送"));

        // Only pause wired: no cancel chip or action.
        let mut pause_only = Harness::send(base.clone(), true, false);
        draw(&mut ctx, &mut target, &mut pause_only);
        assert_eq!(pause_only.view.probes.pause.len(), 1);
        assert!(pause_only.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(!labels.iter().any(|label| label.contains("取消")));

        // Both unwired: read-only surface with no transfer controls.
        let mut none = Harness::send(base, false, false);
        draw(&mut ctx, &mut target, &mut none);
        assert!(none.view.probes.pause.is_empty());
        assert!(none.view.probes.cancel.is_empty());
        let labels = accessibility_labels(&ctx);
        assert!(!labels
            .iter()
            .any(|label| label.contains("取消") || label == "暂停" || label == "继续"));
    }

    /// Physical RGB (alpha masked) of one chart-canvas-local pixel.
    fn chart_rgb(target: &cpui::Offscreen, rect: Rect, lx: i32, ly: i32) -> u32 {
        let shot = target.snapshot();
        let ox = rect.x.round() as i32;
        let oy = rect.y.round() as i32;
        let px = (ox + lx).max(0) as u32;
        let py = (oy + ly).max(0) as u32;
        assert!(
            px < shot.width && py < shot.height,
            "chart pixel ({lx},{ly}) outside shot"
        );
        shot.pixels[(py * shot.width + px) as usize] & 0x00ff_ffff
    }

    /// First chart-local pixel with exactly this RGB, if any.
    fn chart_find_rgb(target: &cpui::Offscreen, rect: Rect, wanted: u32) -> Option<(i32, i32)> {
        let w = rect.w.round() as i32;
        let h = rect.h.round() as i32;
        for ly in 0..h {
            for lx in 0..w {
                if chart_rgb(target, rect, lx, ly) == wanted {
                    return Some((lx, ly));
                }
            }
        }
        None
    }

    const RGB_SURFACE: u32 = 0xFBFBFB;
    const RGB_SUCCESS_MID_2: u32 = 0xA7E591;
    const RGB_SUCCESS_BRIGHT: u32 = 0x06B025;
    const RGB_SUCCESS_SOFT: u32 = 0xCDEFD3;
    const RGB_WARNING: u32 = 0x9D5D00;
    const RGB_INK: u32 = 0x1A1A1A;

    fn expanded_snapshot(op: TransferOp, sending_now: bool) -> TransferSnapshot {
        let mut s = snap(vec![op]);
        s.details = true;
        s.sending_now = sending_now;
        s
    }

    /// Draws one expanded snapshot twice (layout then paint) and returns the
    /// offscreen frame together with the chart canvas rect recorded in-paint.
    fn draw_expanded(snapshot: TransferSnapshot) -> (cpui::Offscreen, Rect, TransferTheme) {
        let theme = TransferTheme::light();
        let mut app = Harness::new(snapshot);
        let (mut ctx, mut target) = offscreen(app.snapshot.window_height());
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        let rect = app.view.probes.chart.expect("expanded speed chart painted");
        assert!((rect.w - 404.0).abs() <= 1.5, "chart width {}", rect.w);
        assert!((rect.h - 76.0).abs() <= 0.5, "chart height {}", rect.h);
        (target, rect, theme)
    }

    #[test]
    fn receive_chart_progress_axis_stops_at_real_completion_and_fills_measured_rate() {
        // User feedback (r31): at 77% the old time-axis speed area + union
        // backdrop covered the whole chart, looking like 100%. Both directions
        // now use real completed-progress x: at 77% tint and solid area stop at
        // 77%, and the measured rate height at each progress point is unchanged.
        let mut running = op("recv-curve#77", OpState::Running);
        running.percent = 77;
        running.chart_fill = 0.77;
        running.curve = vec![
            (100.0, 70.0),
            (250.0, 55.0),
            (420.0, 32.0),
            (600.0, 30.0),
            (760.0, 50.0),
        ];
        running.guide_y = 50.0;
        running.speed_text = "速度: 66.0 MB/秒".to_owned();
        let (target, rect, _) = draw_expanded(expanded_snapshot(running, false));
        let sx = rect.w / 1000.0;
        let px = |view: f32| (view * sx).round() as i32;

        // Pale backdrop is real completion only, both above and below the curve.
        assert_eq!(chart_rgb(&target, rect, 8, 4), RGB_SUCCESS_MID_2);
        assert_eq!(chart_rgb(&target, rect, px(320.0), 4), RGB_SUCCESS_MID_2);
        assert_eq!(chart_rgb(&target, rect, px(750.0), 4), RGB_SUCCESS_MID_2);
        // Solid measured-rate area exists under its curve inside completed x.
        assert_eq!(chart_rgb(&target, rect, px(520.0), 60), RGB_SUCCESS_BRIGHT);
        assert_eq!(chart_rgb(&target, rect, px(520.0), 4), RGB_SUCCESS_MID_2);
        assert_eq!(chart_rgb(&target, rect, px(740.0), 60), RGB_SUCCESS_BRIGHT);
        // The remaining 23% stays surface; nothing looks complete early.
        assert_eq!(chart_rgb(&target, rect, px(820.0), 4), RGB_SURFACE);
        assert_eq!(chart_rgb(&target, rect, px(820.0), 60), RGB_SURFACE);
        assert_eq!(chart_rgb(&target, rect, px(950.0), 4), RGB_SURFACE);
        assert_eq!(chart_rgb(&target, rect, px(950.0), 70), RGB_SURFACE);
        // The current-rate guide stays ink on top across the full width.
        assert_eq!(chart_rgb(&target, rect, px(950.0), 50), RGB_INK);
        assert_eq!(chart_rgb(&target, rect, px(250.0), 50), RGB_INK);
    }

    #[test]
    fn receive_chart_pause_keeps_progress_background_and_fills_frozen_rate_area_amber() {
        let mut running = op("recv-curve#25", OpState::Running);
        running.percent = 25;
        running.chart_fill = 0.25;
        running.curve = vec![
            (10.0, 70.0),
            (70.0, 52.0),
            (140.0, 30.0),
            (210.0, 30.0),
            (240.0, 55.0),
        ];
        running.guide_y = 55.0;
        let (target, rect, _) = draw_expanded(expanded_snapshot(running.clone(), false));
        let sx = rect.w / 1000.0;
        let px = |view: f32| (view * sx).round() as i32;
        let lx = px(140.0);
        let past_progress = px(350.0);
        assert_eq!(chart_rgb(&target, rect, lx, 60), RGB_SUCCESS_BRIGHT);
        assert_eq!(chart_rgb(&target, rect, lx, 4), RGB_SUCCESS_MID_2);
        assert_eq!(chart_rgb(&target, rect, past_progress, 4), RGB_SURFACE);
        assert_eq!(chart_rgb(&target, rect, past_progress, 60), RGB_SURFACE);
        assert_eq!(chart_find_rgb(&target, rect, RGB_WARNING), None);

        // Paused: the same frozen shape is recoloured amber and remains inside
        // the real 25% completion zone; the pale backdrop stays above it there.
        let mut paused = running;
        paused.state = OpState::Paused;
        paused.guide_y = 75.0;
        paused.flow_on = false;
        paused.speed_text = "速度: 已暂停".to_owned();
        let (paused_target, paused_rect, _) = draw_expanded(expanded_snapshot(paused, false));
        assert_eq!(
            chart_rgb(&paused_target, paused_rect, lx, 60),
            RGB_WARNING,
            "frozen measured-rate area is warning amber while paused"
        );
        assert_eq!(
            chart_find_rgb(&paused_target, paused_rect, RGB_SUCCESS_BRIGHT),
            None,
            "no running-vivid area while paused"
        );
        assert_eq!(
            chart_rgb(&paused_target, paused_rect, lx, 4),
            RGB_SUCCESS_MID_2,
            "real completed-progress background remains above paused area"
        );
        assert_eq!(
            chart_rgb(&paused_target, paused_rect, px(200.0), 60),
            RGB_WARNING,
            "amber area stays frozen only inside completed progress"
        );
        assert_eq!(
            chart_rgb(&paused_target, paused_rect, past_progress, 60),
            RGB_SURFACE,
            "paused chart never extends past real completion"
        );
        assert_eq!(
            chart_rgb(&paused_target, paused_rect, px(650.0), 75),
            RGB_INK,
            "paused guide idles at baseline"
        );
    }

    #[test]
    fn receive_backdrop_and_rate_area_are_clipped_to_real_progress() {
        // Completed progress and curve are no longer allowed to overhang each
        // other: at 0% nothing is tinted/filled; stale or hostile points beyond
        // the completed fraction are clipped; real progress ahead of a short
        // curve shows pale background without inventing vivid speed area.
        let mut fresh = op("recv-progress#0", OpState::Running);
        fresh.percent = 0;
        fresh.chart_fill = 0.0;
        fresh.curve = vec![(10.0, 30.0), (250.0, 24.0), (500.0, 40.0), (800.0, 60.0)];
        fresh.guide_y = 75.0;
        let (zero_target, zero_rect, _) = draw_expanded(expanded_snapshot(fresh.clone(), false));
        assert_eq!(
            chart_find_rgb(&zero_target, zero_rect, RGB_SUCCESS_MID_2),
            None,
            "0% completion has no progress tint"
        );
        assert_eq!(
            chart_find_rgb(&zero_target, zero_rect, RGB_SUCCESS_BRIGHT),
            None,
            "0% completion has no solid rate area"
        );

        // 25% done but a longer curve supplied: only 0..25% may be painted.
        let mut clipped = fresh;
        clipped.id = OperationId::new("recv-progress#25-long-curve");
        clipped.percent = 25;
        clipped.chart_fill = 0.25;
        let (clipped_target, clipped_rect, _) = draw_expanded(expanded_snapshot(clipped, false));
        let csx = clipped_rect.w / 1000.0;
        let cpx = |view: f32| (view * csx).round() as i32;
        assert_eq!(
            chart_rgb(&clipped_target, clipped_rect, cpx(240.0), 60),
            RGB_SUCCESS_BRIGHT
        );
        assert_eq!(
            chart_rgb(&clipped_target, clipped_rect, cpx(320.0), 60),
            RGB_SURFACE
        );
        assert_eq!(
            chart_rgb(&clipped_target, clipped_rect, cpx(790.0), 60),
            RGB_SURFACE,
            "solid area is clipped to real completion"
        );
        assert_eq!(
            chart_rgb(&clipped_target, clipped_rect, cpx(760.0), 4),
            RGB_SURFACE,
            "pale backdrop stops at real completion"
        );

        // Reverse: real completion 80%, measured curve only reaches x=300.
        let mut progress_ahead = op("recv-progress#80-short-curve", OpState::Running);
        progress_ahead.percent = 80;
        progress_ahead.chart_fill = 0.80;
        progress_ahead.curve = vec![(10.0, 30.0), (250.0, 24.0), (300.0, 30.0)];
        progress_ahead.guide_y = 75.0;
        let (filled_target, filled_rect, _) =
            draw_expanded(expanded_snapshot(progress_ahead, false));
        let sx = filled_rect.w / 1000.0;
        let px = |view: f32| (view * sx).round() as i32;
        assert_eq!(
            chart_rgb(&filled_target, filled_rect, px(790.0), 4),
            RGB_SUCCESS_MID_2,
            "pale background covers real completed progress"
        );
        assert_eq!(
            chart_rgb(&filled_target, filled_rect, px(790.0), 70),
            RGB_SUCCESS_MID_2,
            "progress ahead of short curve shows no invented vivid speed area"
        );
        assert_eq!(
            chart_rgb(&filled_target, filled_rect, px(150.0), 50),
            RGB_SUCCESS_BRIGHT
        );
        assert_eq!(
            chart_rgb(&filled_target, filled_rect, px(830.0), 4),
            RGB_SURFACE
        );
        assert_eq!(
            chart_rgb(&filled_target, filled_rect, px(830.0), 70),
            RGB_SURFACE
        );
    }

    #[test]
    fn sending_and_receiving_draw_identical_charts_for_same_full_progress_inputs() {
        // Literal reuse regression: same op at full real progress means both
        // direction flags execute the one shared painter and must produce
        // pixel-for-pixel identical chart output (pale background + vivid fill).
        let mut shared = op("shared-chart-style", OpState::Running);
        shared.percent = 100;
        shared.chart_fill = 1.0;
        shared.curve = vec![
            (10.0, 70.0),
            (120.0, 52.0),
            (220.0, 30.0),
            (320.0, 30.0),
            (420.0, 55.0),
        ];
        shared.guide_y = 55.0;
        shared.speed_text = "速度: 57.2 MB/秒".to_owned();
        let (send_target, send_rect, _) = draw_expanded(expanded_snapshot(shared.clone(), true));
        let (recv_target, recv_rect, _) = draw_expanded(expanded_snapshot(shared, false));
        assert!(
            (send_rect.w - recv_rect.w).abs() < 0.5 && (send_rect.h - recv_rect.h).abs() < 0.5,
            "both directions use the same chart geometry"
        );
        let w = send_rect.w.round() as i32;
        let h = send_rect.h.round() as i32;
        let mut differing = 0;
        for ly in 0..h {
            for lx in 0..w {
                if chart_rgb(&send_target, send_rect, lx, ly)
                    != chart_rgb(&recv_target, recv_rect, lx, ly)
                {
                    differing += 1;
                }
            }
        }
        assert_eq!(differing, 0, "send/receive chart pixels must match");
        // And both really contain the requested screenshot-2 style: pale
        // completed background above, solid vivid area below the curve.
        assert_eq!(chart_rgb(&recv_target, recv_rect, 8, 4), RGB_SUCCESS_MID_2);
        assert_eq!(
            chart_rgb(&recv_target, recv_rect, 80, 60),
            RGB_SUCCESS_BRIGHT
        );
        assert_eq!(
            chart_rgb(&send_target, send_rect, 80, 60),
            RGB_SUCCESS_BRIGHT
        );
    }

    #[test]
    fn send_r24_chart_regression_keeps_completed_zone_clip_and_vivid_curve() {
        // Sending keeps the r24 painter verbatim: real completed fraction
        // background, causal send curve clipped at that fraction, ink guide.
        let mut send = op("send-r24#1", OpState::Running);
        send.percent = 50;
        send.chart_fill = 0.5;
        send.curve = vec![(100.0, 40.0), (300.0, 30.0), (450.0, 50.0), (700.0, 20.0)];
        send.guide_y = 30.0;
        send.speed_text = "速度: 8.0 MB/s".to_owned();
        let (target, rect, _) = draw_expanded(expanded_snapshot(send, true));
        let sx = rect.w / 1000.0;
        let px = |view: f32| (view * sx).round() as i32;
        let completed_px = rect.w * 0.5;

        // Inside the real completed zone above the measured curve: r24
        // success_mid_2 background is still present.
        assert_eq!(
            chart_rgb(&target, rect, 8, 4),
            RGB_SUCCESS_MID_2,
            "send completed-zone background preserved"
        );
        // Vivid measured send curve area is painted below the curve inside the clip.
        assert_eq!(chart_rgb(&target, rect, px(297.0), 60), RGB_SUCCESS_BRIGHT);
        // The r24 curve is clipped at completed fraction: the measured point at
        // x=700 lies beyond the 50% clip and never paints.
        assert_eq!(
            chart_find_rgb(&target, rect, RGB_SUCCESS_BRIGHT).is_some(),
            true
        );
        let mut vivid_right_of_clip = None;
        let w = rect.w.round() as i32;
        let h = rect.h.round() as i32;
        for ly in 0..h {
            for lx in (completed_px.round() as i32 + 2)..w {
                if chart_rgb(&target, rect, lx, ly) == RGB_SUCCESS_BRIGHT {
                    vivid_right_of_clip = Some((lx, ly));
                }
            }
        }
        assert_eq!(
            vivid_right_of_clip, None,
            "send curve must stay clipped to real completed fraction"
        );
        // Beyond the completed clip the old white/grid background remains;
        // ink guide still spans the full width at its fixed height.
        // (830‰ avoids the 80% vertical grid line of the send painter.)
        assert_eq!(chart_rgb(&target, rect, px(830.0), 40), RGB_SURFACE);
        assert_eq!(chart_rgb(&target, rect, px(830.0), 30), RGB_INK);
    }
}
